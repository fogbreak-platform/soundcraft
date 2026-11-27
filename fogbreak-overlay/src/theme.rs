#![cfg(target_arch = "wasm32")]

use egui::{Color32, Context, Stroke};

pub const ACCENT: Color32 = Color32::from_rgb(0x08, 0x7F, 0x9C);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0x0A, 0x95, 0xB8);

pub const DARK_BG: Color32 = Color32::from_rgb(0x11, 0x18, 0x21);
pub const DARK_PANEL: Color32 = Color32::from_rgb(0x1A, 0x24, 0x31);
pub const DARK_ELEVATED: Color32 = Color32::from_rgb(0x22, 0x30, 0x41);
pub const DARK_BORDER: Color32 = Color32::from_rgb(0x2C, 0x3B, 0x4D);
pub const DARK_TEXT: Color32 = Color32::from_rgb(0xEA, 0xF1, 0xF7);

pub const LIGHT_BG: Color32 = Color32::from_rgb(0xF7, 0xFA, 0xFC);
pub const LIGHT_PANEL: Color32 = Color32::from_rgb(0xFF, 0xFF, 0xFF);
pub const LIGHT_ELEVATED: Color32 = Color32::from_rgb(0xEE, 0xF4, 0xF8);
pub const LIGHT_BORDER: Color32 = Color32::from_rgb(0xCB, 0xD8, 0xE2);
pub const LIGHT_TEXT: Color32 = Color32::from_rgb(0x11, 0x18, 0x21);

/// Apply Fogbreak Tidal Strata accents cleanly atop the studio visuals when needed.
pub fn apply_palette(ctx: &Context, dark: bool) {
    let target_panel = if dark { DARK_PANEL } else { LIGHT_PANEL };
    let style = ctx.global_style();
    let already_applied = style.visuals.selection.bg_fill == ACCENT && style.visuals.panel_fill == target_panel;
    if already_applied {
        return;
    }

    let (bg, panel, elevated, border, ink) = if dark {
        (DARK_BG, DARK_PANEL, DARK_ELEVATED, DARK_BORDER, DARK_TEXT)
    } else {
        (LIGHT_BG, LIGHT_PANEL, LIGHT_ELEVATED, LIGHT_BORDER, LIGHT_TEXT)
    };

    ctx.all_styles_mut(|style| {
        let v = &mut style.visuals;
        v.dark_mode = dark;
        v.panel_fill = panel;
        v.window_fill = panel;
        v.faint_bg_color = elevated;
        v.extreme_bg_color = bg;
        v.selection.bg_fill = ACCENT;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.hyperlink_color = ACCENT;
        v.window_stroke = Stroke::new(1.0, border);
        v.widgets.noninteractive.bg_fill = panel;
        v.widgets.noninteractive.weak_bg_fill = panel;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, border);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, ink);
        v.widgets.inactive.bg_fill = elevated;
        v.widgets.inactive.weak_bg_fill = elevated;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, border);
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, ink);
        v.widgets.hovered.bg_fill = ACCENT_HOVER;
        v.widgets.hovered.weak_bg_fill = ACCENT_HOVER;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
        v.widgets.active.bg_fill = ACCENT;
        v.widgets.active.weak_bg_fill = ACCENT;
    });

    if let Some(doc) = web_sys::window().and_then(|w| w.document())
        && let Some(body) = doc.body()
        && let Ok(el) = wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlElement>(body)
    {
        let css_bg = if dark { "#111821" } else { "#F7FAFC" };
        let _ = el.style().set_property("background", css_bg);
    }
}
