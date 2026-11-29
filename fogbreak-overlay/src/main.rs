#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

mod project_bridge;

#[cfg(target_arch = "wasm32")]
mod fonts;
#[cfg(target_arch = "wasm32")]
mod host_bridge;
#[cfg(target_arch = "wasm32")]
mod theme;

#[cfg(target_arch = "wasm32")]
mod web_app {
    use crate::host_bridge::{HostBridge, deliver_file};
    use crate::theme;
    use soundcraft_engine::{Engine, io};
    use soundcraft_ui_egui::dialogs::Dialog;
    use soundcraft_ui_egui::localization::{self, Language};
    use soundcraft_ui_egui::localized_format;
    use soundcraft_ui_egui::sampler_window::SampleRead;
    use soundcraft_ui_egui::theme::ThemePreset;
    use soundcraft_ui_egui::{ControlRequest, Services, SoundApp};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::mpsc::channel;
    use wasm_bindgen::JsCast as _;

    const CANVAS_ID: &str = "fogbreak_canvas";
    const LOADING_ID: &str = "fogbreak_loading";
    const SESSION_EXTS: &[&str] = &[io::BUNDLE_EXTENSION, soundcraft_model::SESSION_EXTENSION];
    const MIDI_EXTS: &[&str] = &["mid", "midi", "smf"];

    #[derive(Debug, Clone, Copy)]
    enum Purpose {
        Session,
        Audio,
        Midi,
    }

    impl Purpose {
        fn of(name: &str) -> Self {
            let ext = name.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
            if SESSION_EXTS.contains(&ext.as_str()) {
                Self::Session
            } else if MIDI_EXTS.contains(&ext.as_str()) {
                Self::Midi
            } else {
                Self::Audio
            }
        }

        fn for_command(cmd: &str) -> Option<Self> {
            match cmd {
                "session.open" => Some(Self::Session),
                "file.import_audio" => Some(Self::Audio),
                "file.import_midi" => Some(Self::Midi),
                _ => None,
            }
        }

        fn filter(self) -> (String, Vec<&'static str>) {
            match self {
                Self::Session => (localization::text("Fogbreak Sound Session").to_owned(), SESSION_EXTS.to_vec()),
                Self::Audio => (localization::text("Audio").to_owned(), craft_audio::DECODE_EXTENSIONS.to_vec()),
                Self::Midi => (localization::text("MIDI").to_owned(), MIDI_EXTS.to_vec()),
            }
        }
    }

    type Inbox = Rc<RefCell<Vec<(Purpose, String, Vec<u8>)>>>;
    type SampleInbox = Rc<RefCell<Vec<(SampleRead, Result<Vec<u8>, String>)>>>;

    struct FogbreakSoundShell {
        app: SoundApp,
        bridge: HostBridge,
        inbox: Inbox,
        samples: SampleInbox,
    }

    impl FogbreakSoundShell {
        fn take_path_prompt(&mut self, ctx: &egui::Context) {
            let purpose = match &self.app.dialogs.open {
                Some(Dialog::PathPrompt { cmd, .. }) => Purpose::for_command(cmd),
                _ => None,
            };
            let Some(purpose) = purpose else { return };
            self.app.dialogs.open = None;
            let (inbox, ctx) = (self.inbox.clone(), ctx.clone());
            let (label, exts) = {
                let _language = localization::enter(self.app.ui.language);
                purpose.filter()
            };
            wasm_bindgen_futures::spawn_local(async move {
                let Some(file) = rfd::AsyncFileDialog::new().add_filter(&label, &exts).pick_file().await else {
                    return;
                };
                let bytes = file.read().await;
                inbox.borrow_mut().push((purpose, file.file_name(), bytes));
                ctx.request_repaint();
            });
        }

        fn take_drops(&mut self, ctx: &egui::Context) {
            let dropped = self.app.take_dropped_files();
            for read in self.app.take_sample_reads() {
                let (samples, ctx) = (self.samples.clone(), ctx.clone());
                wasm_bindgen_futures::spawn_local(async move {
                    let bytes = read.file.bytes_async().await;
                    samples.borrow_mut().push((read, bytes));
                    ctx.request_repaint();
                });
            }
            for f in dropped {
                let name = f
                    .path()
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Audio.wav".into());
                let (inbox, ctx) = (self.inbox.clone(), ctx.clone());
                wasm_bindgen_futures::spawn_local(async move {
                    match f.bytes_async().await {
                        Ok(bytes) => {
                            inbox.borrow_mut().push((Purpose::of(&name), name, bytes));
                            ctx.request_repaint();
                        }
                        Err(e) => log::error!("couldn't read dropped file {name}: {e}"),
                    }
                });
            }
        }

        fn handle_import(&mut self, purpose: Purpose, name: String, bytes: Vec<u8>) {
            let _language = localization::enter(self.app.ui.language);
            let e = &mut self.app.engine;
            let at = e.session().edit.selection.start.max(0);
            let result = match purpose {
                Purpose::Session => return soundcraft_ui_egui::dialogs::open_session_bytes(&mut self.app, name, bytes),
                Purpose::Audio => {
                    let before = e.session_arc();
                    io::import_audio_bytes(e, &name, &bytes, None, None, at).map(|_| {
                        e.push_undo(localization::text("Import Audio"), before);
                        localized_format!("Imported {name}", name = name)
                    })
                }
                Purpose::Midi => {
                    let before = e.session_arc();
                    io::import_midi_bytes(e, &bytes, at, true).map(|_| {
                        e.push_undo(localization::text("Import MIDI"), before);
                        localized_format!("Imported {name}", name = name)
                    })
                }
            };
            self.app.ui.status = result.unwrap_or_else(|err| err.to_string());
        }
    }

    impl eframe::App for FogbreakSoundShell {
        fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            self.take_drops(ctx);
            self.take_path_prompt(ctx);
            let pending = std::mem::take(&mut *self.inbox.borrow_mut());
            for (purpose, name, bytes) in pending {
                self.handle_import(purpose, name, bytes);
            }
            let samples = std::mem::take(&mut *self.samples.borrow_mut());
            for (read, bytes) in samples {
                self.app.load_sample_bytes(&read, bytes);
            }
            self.app.logic(ctx);
            let dark = !soundcraft_ui_egui::theme::wants_light(ctx, self.app.ui.theme);
            theme::apply_palette(ctx, dark);
            self.bridge.pump(&mut self.app, ctx);
            self.take_path_prompt(ctx);
            self.app.close_path(ctx);
        }

        fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
            self.app.raw_input_hook(ctx, raw);
            self.app.before_input(ctx);
        }

        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            self.app.ui(ui);
        }
    }

    fn browser_language() -> Language {
        web_sys::window()
            .and_then(|w| w.navigator().language())
            .and_then(|tag| Language::parse(&tag))
            .unwrap_or_default()
    }

    fn query() -> String {
        web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default()
    }

    pub fn start() {
        eframe::WebLogger::init(log::LevelFilter::Info).ok();
        io::set_deliver(deliver_file);
        wasm_bindgen_futures::spawn_local(async {
            let _language = localization::enter(browser_language());
            if let Some(el) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.get_element_by_id(LOADING_ID))
            {
                el.set_text_content(Some(localization::text("Loading Fogbreak Sound…")));
            }
            let Some(document) = web_sys::window().and_then(|w| w.document()) else {
                log::error!("no document");
                return;
            };
            let Some(canvas) = document
                .get_element_by_id(CANVAS_ID)
                .and_then(|e| e.dyn_into::<web_sys::HtmlCanvasElement>().ok())
            else {
                log::error!("missing <canvas id=\"{CANVAS_ID}\">");
                return;
            };
            let mut options = eframe::WebOptions::default();
            if query().contains("webgl")
                && let eframe::egui_wgpu::WgpuSetup::CreateNew(create) = &mut options.wgpu_options.wgpu_setup
            {
                create.instance_descriptor.backends = eframe::wgpu::Backends::GL;
            }
            let result = eframe::WebRunner::new()
                .start(
                    canvas,
                    options,
                    Box::new(move |cc| {
                        soundcraft_ui_egui::framework::install_headless(&cc.egui_ctx);
                        let (tx, rx): (_, std::sync::mpsc::Receiver<ControlRequest>) = channel();
                        let bridge = HostBridge::install(&cc.egui_ctx, tx);
                        let engine = if query().contains("empty") {
                            Engine::default()
                        } else {
                            soundcraft_engine::demo::demo_engine()
                        };
                        let player = soundcraft_playback::Player::new(Arc::new(engine.session().clone()));
                        let mut app = SoundApp::new(engine, Some(player), Services::default()).with_control(rx);
                        // Song Studio's typography; the app installs it on its first frame.
                        app.set_custom_fonts(crate::fonts::definitions());
                        let q = query();
                        app.ui.embedded_chrome = q.contains("embedded");
                        let preset = if q.contains("preset=soundcraft") { ThemePreset::Soundcraft } else { theme::DEFAULT_PRESET };
                        let dark = !soundcraft_ui_egui::theme::wants_light(&cc.egui_ctx, app.ui.theme);
                        theme::set_preset(&cc.egui_ctx, preset, dark);
                        Ok(Box::new(FogbreakSoundShell {
                            app,
                            bridge,
                            inbox: Rc::default(),
                            samples: Rc::default(),
                        }))
                    }),
                )
                .await;
            if let Some(el) = document.get_element_by_id(LOADING_ID) {
                match result {
                    Ok(()) => el.remove(),
                    Err(e) => el.set_text_content(Some(&format!(
                        "{} {}",
                        localized_format!("Fogbreak Sound failed to start: {}", format!("{e:?}")),
                        localization::text("A browser with WebGPU or WebGL2 is required.")
                    ))),
                }
            }
        });
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {
    web_app::start();
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {}
