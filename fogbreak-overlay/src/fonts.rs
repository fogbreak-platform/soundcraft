#![cfg(target_arch = "wasm32")]
//! Fogbreak typography aligned with `fogbreak-craft-theme`:
//! registers `Geist` (`FONT_FAMILY_SANS`) and `Geist Mono` (`FONT_FAMILY_MONO`) backed by
//! bundled SIL OFL faces and symbol fallbacks, enforcing the `>= 12px` (`MIN_FONT_SIZE_PX`) floor.

use egui::{Context, FontData, FontDefinitions, FontFamily, FontId, TextStyle};
use fogbreak_craft_theme::{FONT_FAMILY_MONO, FONT_FAMILY_SANS, MIN_FONT_SIZE_PX, clamp_font_size};
use std::sync::Arc;

const INTER_REGULAR: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
const INTER_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.ttf");
const JETBRAINS_MONO: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf");
const SYMBOLS: &[u8] = include_bytes!("../assets/fonts/NotoSansSymbols2-Regular.ttf");

/// The family SoundApp draws bold text in, and the framework's semibold family.
const BOLD: &str = "bold";
const SEMIBOLD: &str = "semibold";

/// Returns a proportional (`Geist`) `FontId` clamped to at least `12.0 px`.
pub fn sans_font(px: f32) -> FontId {
    FontId::new(clamp_font_size(px), FontFamily::Proportional)
}

/// Returns a bold `FontId` clamped to at least `12.0 px`.
pub fn bold_font(px: f32) -> FontId {
    FontId::new(clamp_font_size(px), FontFamily::Name(BOLD.into()))
}

/// Returns a monospace (`Geist Mono`) `FontId` clamped to at least `12.0 px`.
pub fn mono_font(px: f32) -> FontId {
    FontId::new(clamp_font_size(px), FontFamily::Monospace)
}

/// Builds `FontDefinitions` mapping `Geist` and `Geist Mono` families alongside `Proportional`,
/// `Monospace`, `bold`, and `semibold`, preserving egui's bundled emoji/icon fallbacks at the end.
pub fn definitions() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    for (name, bytes) in [
        ("geist-sans-regular", INTER_REGULAR),
        ("geist-sans-semibold", INTER_SEMIBOLD),
        ("geist-mono-regular", JETBRAINS_MONO),
        ("noto-symbols-2", SYMBOLS),
    ] {
        fonts.font_data.insert(name.into(), Arc::new(FontData::from_static(bytes)));
    }
    let egui_proportional = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let egui_mono = fonts.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();
    let with = |lead: &str, rest: &[String]| -> Vec<String> {
        let mut family = vec![lead.to_owned(), "geist-mono-regular".to_owned(), "noto-symbols-2".to_owned()];
        for item in rest {
            if !family.contains(item) {
                family.push(item.clone());
            }
        }
        family
    };
    let proportional = with("geist-sans-regular", &egui_proportional);
    let bold = with("geist-sans-semibold", &egui_proportional);
    let mut mono = vec!["geist-mono-regular".to_owned(), "noto-symbols-2".to_owned()];
    for item in egui_mono {
        if !mono.contains(&item) {
            mono.push(item);
        }
    }
    fonts.families.insert(FontFamily::Proportional, proportional.clone());
    fonts.families.insert(FontFamily::Monospace, mono.clone());
    fonts.families.insert(FontFamily::Name(FONT_FAMILY_SANS.into()), proportional);
    fonts.families.insert(FontFamily::Name(FONT_FAMILY_MONO.into()), mono);
    fonts.families.insert(FontFamily::Name(BOLD.into()), bold.clone());
    fonts.families.insert(FontFamily::Name(SEMIBOLD.into()), bold);
    fonts
}

/// Clamps every default `egui::TextStyle` in `ctx` to at least `MIN_FONT_SIZE_PX` (`12.0`).
pub fn apply_clamped_text_styles(ctx: &Context) {
    ctx.all_styles_mut(|style| {
        for (text_style, font_id) in &mut style.text_styles {
            let floor = match text_style {
                TextStyle::Heading => clamp_font_size(font_id.size.max(16.0)),
                TextStyle::Small => MIN_FONT_SIZE_PX,
                _ => clamp_font_size(font_id.size),
            };
            font_id.size = floor;
        }
    });
}
