#![cfg(target_arch = "wasm32")]
//! Fogbreak Craft theme alignment (`fogbreak-craft-theme`):
//! Monterey Shale (`#18222F`) dark / Carmel Stone (`#E8EEF3`) light, Tideway Teal (`#087F9C`)
//! accent, `Geist >= 12px` text floor, and `EmbeddedChrome` suppression.

use crate::fonts;
use egui::{Color32, Context, Stroke};
use fogbreak_craft_theme::{
    CARMEL_STONE_RGB, EmbeddedChrome, FOGBREAK_TEAL_RGB, MONTEREY_SHALE_RGB, ThemePalette, palette as craft_palette,
    validate_palette,
};
use soundcraft_ui_egui::SoundApp;
use soundcraft_ui_egui::theme::{self, ThemePreset};
use std::cell::Cell;

/// Default studio preset applied before `fogbreak-craft-theme` token alignment.
pub const DEFAULT_PRESET: ThemePreset = ThemePreset::SongStudio;

thread_local! {
    /// Page background last written to `document.body`, updated only on change.
    static PAGE_BG: Cell<Option<[u8; 3]>> = const { Cell::new(None) };
}

pub fn color32(rgb: [u8; 3]) -> Color32 {
    Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}

/// Returns the validated `fogbreak-craft-theme` palette for `dark`.
pub fn active_palette(dark: bool) -> ThemePalette {
    let p = craft_palette(dark);
    if validate_palette(&p).is_err() {
        return ThemePalette {
            background: if dark { MONTEREY_SHALE_RGB } else { CARMEL_STONE_RGB },
            accent: FOGBREAK_TEAL_RGB,
            ..p
        };
    }
    p
}

/// Applies `EmbeddedChrome` settings onto `SoundApp`.
pub fn apply_embedded_chrome(app: &mut SoundApp, chrome: EmbeddedChrome) {
    app.ui.embedded_chrome = chrome.suppress_native_menus();
}

/// Selects `preset` and applies both studio tokens and `fogbreak-craft-theme` palette + font floor.
pub fn set_preset(ctx: &Context, preset: ThemePreset, dark: bool) {
    theme::set_preset(preset);
    theme::apply(ctx, !dark);
    apply_palette(ctx, dark);
}

/// Aligns `egui` visuals, `Geist >= 12px` text styles, and the host `document.body` background
/// with `fogbreak-craft-theme` (`#18222F` dark / `#E8EEF3` light).
pub fn apply_palette(ctx: &Context, dark: bool) {
    let craft = active_palette(dark);
    let bg = color32(craft.background);
    let surface = color32(craft.surface);
    let text = color32(craft.text);
    let border = color32(craft.border);
    let accent = color32(craft.accent);

    let style = ctx.global_style();
    if style.visuals.window_fill != bg
        || style.visuals.panel_fill != surface
        || style.visuals.hyperlink_color != accent
        || style.visuals.selection.bg_fill != accent
    {
        ctx.all_styles_mut(|s| {
            s.visuals.dark_mode = dark;
            s.visuals.window_fill = bg;
            s.visuals.panel_fill = surface;
            s.visuals.faint_bg_color = surface;
            s.visuals.extreme_bg_color = bg;
            s.visuals.hyperlink_color = accent;
            s.visuals.selection.bg_fill = accent;
            s.visuals.selection.stroke = Stroke::new(1.0, text);
            s.visuals.widgets.noninteractive.bg_fill = surface;
            s.visuals.widgets.noninteractive.fg_stroke.color = text;
            s.visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, border);
            s.visuals.widgets.inactive.bg_fill = surface;
            s.visuals.widgets.inactive.weak_bg_fill = surface;
            s.visuals.widgets.inactive.fg_stroke.color = text;
            s.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, border);
            s.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, accent);
            s.visuals.widgets.active.bg_stroke = Stroke::new(1.0, accent);
        });
        fonts::apply_clamped_text_styles(ctx);
    }

    if PAGE_BG.with(Cell::get) == Some(craft.background) {
        return;
    }
    if let Some(doc) = web_sys::window().and_then(|w| w.document())
        && let Some(body) = doc.body()
    {
        let css = format!("#{:02X}{:02X}{:02X}", craft.background[0], craft.background[1], craft.background[2]);
        if body.style().set_property("background", &css).is_ok() {
            PAGE_BG.with(|c| c.set(Some(craft.background)));
        }
    }
}
