#![cfg(target_arch = "wasm32")]
//! Fogbreak's look on top of the studio's own theme system: the overlay picks a
//! [`ThemePreset`] (Song Studio by default) and lets `soundcraft_ui_egui::theme` paint every panel
//! from its tokens, so nothing here fights the studio's fills. What is left for the overlay is the
//! page around the canvas and the few egui visuals the tokens do not cover.

use egui::{Context, Stroke};
use soundcraft_ui_egui::theme::{self, ThemePreset, Tokens};
use std::cell::Cell;

/// The preset the overlay starts with.
pub const DEFAULT_PRESET: ThemePreset = ThemePreset::SongStudio;

thread_local! {
    /// The page background last written, so it is set only when it changes.
    static PAGE_BG: Cell<Option<[u8; 3]>> = const { Cell::new(None) };
}

/// Make `preset` the studio's palette family and apply it now for the given appearance.
pub fn set_preset(ctx: &Context, preset: ThemePreset, dark: bool) {
    theme::set_preset(preset);
    theme::apply(ctx, !dark);
    apply_palette(ctx, dark);
}

/// Keep the overlay's extras in step with the studio palette: links and selection outlines in the
/// accent, and the page behind the canvas in the window colour. Cheap when nothing changed.
pub fn apply_palette(ctx: &Context, dark: bool) {
    let t = if theme::is_light() == !dark { Tokens::current() } else { theme::current_preset().tokens(!dark) };
    let style = ctx.global_style();
    if style.visuals.hyperlink_color != t.accent || style.visuals.selection.stroke.color != t.accent_dark {
        ctx.all_styles_mut(|style| {
            style.visuals.hyperlink_color = t.accent;
            style.visuals.selection.stroke = Stroke::new(1.0, t.accent_dark);
        });
    }
    let bg = [t.window_bg.r(), t.window_bg.g(), t.window_bg.b()];
    if PAGE_BG.with(Cell::get) == Some(bg) {
        return;
    }
    if let Some(doc) = web_sys::window().and_then(|w| w.document())
        && let Some(body) = doc.body()
    {
        let css = format!("#{:02X}{:02X}{:02X}", bg[0], bg[1], bg[2]);
        if body.style().set_property("background", &css).is_ok() {
            PAGE_BG.with(|c| c.set(Some(bg)));
        }
    }
}
