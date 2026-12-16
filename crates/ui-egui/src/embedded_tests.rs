//! Embedding hosts: the chrome the host replaces is left out, and plugin windows can be handed to it.

use crate::{Services, SoundApp};
use egui::{RawInput, Rect, pos2, vec2};
use serde_json::json;

fn frame(app: &mut SoundApp, ctx: &egui::Context) -> Vec<String> {
    let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 700.0));
    let mut raw = RawInput { screen_rect: Some(rect), ..Default::default() };
    app.raw_input_hook(ctx, &mut raw);
    let mut out = ctx.run_ui(raw, |ui| {
        app.logic(ui.ctx());
        app.ui(ui);
    });
    out.textures_delta.clear();
    out.shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
            _ => None,
        })
        .collect()
}

/// The text the Edit window paints, once the first layout has settled.
fn edit_texts(embedded: bool) -> Vec<String> {
    let _palette = crate::theme::lock_test_palette();
    let ctx = egui::Context::default();
    crate::framework::install_headless(&ctx);
    let mut app = SoundApp::new(soundcraft_engine::demo::demo_engine(), None, Services::default());
    app.ui.embedded_chrome = embedded;
    let mut texts = Vec::new();
    for _ in 0..4 {
        texts = frame(&mut app, &ctx);
    }
    texts
}

#[test]
fn embedded_chrome_leaves_out_the_menu_and_status_bars_only() {
    let has = |texts: &[String], needle: &str| texts.iter().any(|t| t.contains(needle));
    let standalone = edit_texts(false);
    let embedded = edit_texts(true);
    // The status bar reads "<session> · <rate> Hz · …"; the menu bar starts with File.
    assert!(has(&standalone, " Hz · "), "a standalone window shows the status bar");
    assert!(has(&standalone, "File"), "a standalone window shows the menu bar");
    assert!(!has(&embedded, " Hz · "), "an embedded window leaves the status bar to the host");
    assert!(!embedded.iter().any(|t| t == "File"), "an embedded window leaves the menu bar to the host");
    for tab in ["MIDI EDITOR", "MEMORY LOCATIONS", "UNDO HISTORY"] {
        assert!(has(&embedded, tab), "the {tab} tab stays when embedded");
    }
}

#[test]
fn plugin_windows_go_to_the_host_selectively_with_native_fallback() {
    let _palette = crate::theme::lock_test_palette();
    let ctx = egui::Context::default();
    crate::framework::install_headless(&ctx);
    let mut engine = soundcraft_engine::Engine::default();
    engine.execute("track.new", &json!({})).unwrap();
    engine.execute("track.new", &json!({"kind": "instrument"})).unwrap();
    let audio = engine.session().tracks[0].id;
    let inst = engine.session().tracks[1].id;
    engine.execute("mix.insert", &json!({"track": audio.0, "slot": 0, "plugin": "gain"})).unwrap();
    engine.execute("mix.instrument", &json!({"track": inst.0, "plugin": crate::sampler_window::SAMPLER})).unwrap();
    let mut app = SoundApp::new(engine, None, Services::default());
    let insert = (audio, 0);
    let sampler = (inst, soundcraft_mix::INSTRUMENT_SLOT);

    // Off by default: the built-in window keeps the request.
    app.ui.plugin_windows = vec![insert];
    let _ = frame(&mut app, &ctx);
    assert!(app.ui.plugin_windows.contains(&insert));
    assert!(app.ui.plugin_handoff.is_empty());

    // On, but selective: a built-in DSP editor and the Sampler keep their native windows.
    app.ui.external_plugin_windows = true;
    app.ui.plugin_windows = vec![insert, sampler];
    let _ = frame(&mut app, &ctx);
    assert!(app.ui.plugin_windows.contains(&insert), "a built-in DSP editor stays native");
    assert!(app.ui.plugin_windows.contains(&sampler), "the Sampler stays native");
    assert!(app.ui.plugin_handoff.is_empty(), "nothing is handed over by default");

    // The host names a built-in prefix: that insert goes to the host, once; the Sampler never does.
    app.ui.plugin_handoff_allow = vec!["gain".to_owned(), crate::sampler_window::SAMPLER.to_owned()];
    app.ui.plugin_windows = vec![insert, sampler];
    let _ = frame(&mut app, &ctx);
    assert!(!app.ui.plugin_windows.contains(&insert), "the allowed insert's window is not drawn");
    assert_eq!(app.ui.plugin_handoff, vec![insert], "the allowed insert goes to the host, once");
    assert!(app.ui.plugin_windows.contains(&sampler), "the Sampler stays native even when named");

    // The host declines it: SoundCraft draws it natively from then on.
    app.ui.plugin_handoff.clear();
    app.ui.plugin_handoff_declined = vec![insert];
    app.ui.plugin_windows = vec![insert];
    let _ = frame(&mut app, &ctx);
    assert!(app.ui.plugin_windows.contains(&insert), "a declined window falls back to native");
    assert!(app.ui.plugin_handoff.is_empty());
}

#[test]
fn handoff_predicate_picks_dream_theater_and_browser_plugins_only() {
    use crate::panels::wants_host_window;
    let none: &[String] = &[];
    let host_drawn =
        ["polyforge", "kitforge:808", "studio-instrument", "stack-lab", "oss-plaitsMacro", "wam:fog-fm6", "faust-live", "desktop-clap", "dt:vocal-studio"];
    for id in host_drawn {
        assert!(wants_host_window(id, none), "{id} is drawn by the host");
    }
    assert!(!wants_host_window(crate::sampler_window::SAMPLER, none), "the Sampler is always native");
    assert!(!wants_host_window("gain", none), "a built-in DSP editor is native");
    assert!(wants_host_window("gain", &["GAIN".to_owned()]), "the host can name built-ins, case-insensitively");
    assert!(!wants_host_window(crate::sampler_window::SAMPLER, &["sampler".to_owned()]), "but never the Sampler");
}
