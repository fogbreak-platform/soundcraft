#![cfg(target_arch = "wasm32")]
//! Song Studio typography: Inter for interface text, JetBrains Mono for counters and numbers, and
//! Noto Sans Symbols 2 as a symbol fallback. All three are under the SIL Open Font License; the
//! licence texts sit beside the files in `assets/fonts/`.

use egui::{FontData, FontDefinitions, FontFamily};
use std::sync::Arc;

const INTER_REGULAR: &[u8] = include_bytes!("../assets/fonts/Inter-Regular.ttf");
const INTER_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/Inter-SemiBold.ttf");
const JETBRAINS_MONO: &[u8] = include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf");
const SYMBOLS: &[u8] = include_bytes!("../assets/fonts/NotoSansSymbols2-Regular.ttf");

/// The family SoundCraft draws bold text in, and the framework's semibold family.
const BOLD: &str = "bold";
const SEMIBOLD: &str = "semibold";

/// egui's bundled faces with Inter in front for text, Inter SemiBold for bold, JetBrains Mono for
/// monospace, and JetBrains Mono plus Noto Sans Symbols 2 behind every family, ahead of egui's own
/// emoji and icon fallbacks (which stay last, so nothing loses a glyph it had).
pub fn definitions() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    for (name, bytes) in [
        ("inter-regular", INTER_REGULAR),
        ("inter-semibold", INTER_SEMIBOLD),
        ("jetbrains-mono", JETBRAINS_MONO),
        ("noto-symbols-2", SYMBOLS),
    ] {
        fonts.font_data.insert(name.into(), Arc::new(FontData::from_static(bytes)));
    }
    let egui_proportional = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let egui_mono = fonts.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();
    let with = |lead: &str, rest: &[String]| -> Vec<String> {
        let mut family = vec![lead.to_owned()];
        family.extend(["jetbrains-mono".to_owned(), "noto-symbols-2".to_owned()]);
        let tail: Vec<String> = rest.iter().filter(|f| !family.contains(f)).cloned().collect();
        family.extend(tail);
        family
    };
    let proportional = with("inter-regular", &egui_proportional);
    let bold = with("inter-semibold", &egui_proportional);
    let mut mono = vec!["jetbrains-mono".to_owned(), "noto-symbols-2".to_owned()];
    let rest: Vec<String> = egui_mono.into_iter().filter(|f| !mono.contains(f)).collect();
    mono.extend(rest);
    fonts.families.insert(FontFamily::Proportional, proportional);
    fonts.families.insert(FontFamily::Monospace, mono);
    fonts.families.insert(FontFamily::Name(BOLD.into()), bold.clone());
    fonts.families.insert(FontFamily::Name(SEMIBOLD.into()), bold);
    fonts
}
