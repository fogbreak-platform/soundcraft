#![cfg(target_arch = "wasm32")]
//! Multi-mount `mount_canvas(canvas, opts) -> Promise<MountHandle>` runtime for `fogbreak-sound-ui`.
//!
//! Shares a SINGLE `Rc<RefCell<SoundApp>>` inside [`SharedSoundState`] across the primary full
//! studio canvas and concurrent `SliceApp` panel views (`piano_roll`, `mixer`, `eq_strip`,
//! `analyzer`, `synth_faceplate`, `arrange`, `waveform`), enforcing `WgpuSetup::Existing` ONLY,
//! zero `COOP`/`COEP`, per-viewport [`ViewportInputMap`], and injected `48 kHz` `@fogbreak/audio-host`.

use crate::fonts;
use crate::host_bridge::{HostBridge, js_to_json, value_to_mount_js};
use crate::slice_contract::{ENGINE_ID, enforce_wgpu_existing};
use crate::slice_views;
use crate::theme;
use fogbreak_craft_mount::{
    AUDIO_HOST_SAMPLE_RATE_HZ, MountLifecycleState, MountOptions, MountRegistry, PanelSlice, REQUIRES_COOP_COEP,
};
use fogbreak_craft_theme::EmbeddedChrome;
use serde_json::{Value, json};
use soundcraft_engine::{Engine, io};
use soundcraft_ui_egui::dialogs::Dialog;
use soundcraft_ui_egui::localization;
use soundcraft_ui_egui::localized_format;
use soundcraft_ui_egui::sampler_window::SampleRead;
use soundcraft_ui_egui::theme::ThemePreset;
use soundcraft_ui_egui::{ControlRequest, Services, SoundApp};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::channel;
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::prelude::wasm_bindgen;
use web_sys::HtmlCanvasElement;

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

#[derive(Clone)]
struct SharedWgpuContext {
    instance: eframe::wgpu::Instance,
    adapter: eframe::wgpu::Adapter,
    device: eframe::wgpu::Device,
    queue: eframe::wgpu::Queue,
}

struct CanvasMountEntry {
    canvas: HtmlCanvasElement,
    runner: Option<eframe::WebRunner>,
    ctx: Option<egui::Context>,
    dark: bool,
    embedded_chrome: bool,
    wgpu_handle_key: Option<String>,
}

/// Shared studio state across all mounted `fogbreak-sound-ui` canvases.
pub struct SharedSoundState {
    pub app: Rc<RefCell<SoundApp>>,
    pub registry: MountRegistry,
    pub host_bridge: HostBridge,
    inbox: Inbox,
    samples: SampleInbox,
    mounts: HashMap<String, CanvasMountEntry>,
    active_driver: Option<String>,
    preset: ThemePreset,
    dark: bool,
}

thread_local! {
    static SHARED_STATE: RefCell<Option<Rc<RefCell<SharedSoundState>>>> = const { RefCell::new(None) };
    static SHARED_WGPU_POOL: RefCell<HashMap<String, SharedWgpuContext>> = RefCell::new(HashMap::new());
}

fn get_or_init_shared(empty_session: bool, dark: bool, preset: ThemePreset) -> Rc<RefCell<SharedSoundState>> {
    SHARED_STATE.with(|slot| {
        if let Some(existing) = slot.borrow().as_ref() {
            return Rc::clone(existing);
        }
        let (tx, rx) = channel::<ControlRequest>();
        let host_bridge = HostBridge::new_shared(tx);
        let engine = if empty_session {
            Engine::default()
        } else {
            soundcraft_engine::demo::demo_engine()
        };
        // Never instantiate a standalone cpal audio output on wasm32; audio routes via @fogbreak/audio-host.
        let mut app = SoundApp::new(engine, None, Services::default()).with_control(rx);
        app.set_custom_fonts(fonts::definitions());
        app.ui.theme = if dark {
            soundcraft_ui_egui::theme::ThemeMode::Dark
        } else {
            soundcraft_ui_egui::theme::ThemeMode::Light
        };
        let state = Rc::new(RefCell::new(SharedSoundState {
            app: Rc::new(RefCell::new(app)),
            registry: MountRegistry::default(),
            host_bridge,
            inbox: Rc::default(),
            samples: Rc::default(),
            mounts: HashMap::new(),
            active_driver: None,
            preset,
            dark,
        }));
        *slot.borrow_mut() = Some(Rc::clone(&state));
        state
    })
}

#[derive(Clone, Debug)]
struct WebDisplay;

impl eframe::egui_wgpu::wgpu::rwh::HasDisplayHandle for WebDisplay {
    fn display_handle(
        &self,
    ) -> Result<eframe::egui_wgpu::wgpu::rwh::DisplayHandle<'_>, eframe::egui_wgpu::wgpu::rwh::HandleError> {
        Ok(eframe::egui_wgpu::wgpu::rwh::DisplayHandle::web())
    }
}

/// Reuses or acquires a single shared/brokered GPU adapter/device/queue and ALWAYS returns
/// `eframe::egui_wgpu::WgpuSetup::Existing` (never creating duplicate contexts).
pub async fn wgpu_setup_existing(
    canvas: &HtmlCanvasElement,
    wgpu_handle_key: Option<&str>,
    prefer_webgl: bool,
) -> Result<eframe::egui_wgpu::WgpuSetup, String> {
    let key = wgpu_handle_key.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("default").to_owned();
    if let Some(cached) = SHARED_WGPU_POOL.with(|pool| pool.borrow().get(&key).cloned()) {
        return Ok(eframe::egui_wgpu::WgpuSetup::Existing(eframe::egui_wgpu::WgpuSetupExisting {
            instance: cached.instance,
            adapter: cached.adapter,
            device: cached.device,
            queue: cached.queue,
        }));
    }

    let backends = if prefer_webgl {
        eframe::wgpu::Backends::GL
    } else {
        eframe::wgpu::Backends::PRIMARY | eframe::wgpu::Backends::GL
    };
    let desc = eframe::wgpu::InstanceDescriptor {
        backends,
        flags: eframe::wgpu::InstanceFlags::from_build_config().with_env(),
        backend_options: eframe::wgpu::BackendOptions::from_env_or_default(),
        memory_budget_thresholds: eframe::wgpu::MemoryBudgetThresholds::default(),
        display: Some(Box::new(WebDisplay)),
    };
    let instance = eframe::wgpu::util::new_instance_with_webgpu_detection(desc).await;
    let surface = instance
        .create_surface(eframe::wgpu::SurfaceTarget::Canvas(canvas.clone()))
        .map_err(|e| format!("failed to create wgpu surface for WgpuSetup::Existing: {e}"))?;
    let adapter = instance
        .request_adapter(&eframe::wgpu::RequestAdapterOptions {
            power_preference: eframe::wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        })
        .await
        .map_err(|e| format!("failed to acquire shared GPU adapter for WgpuSetup::Existing: {e}"))?;
    let limits = if adapter.get_info().backend == eframe::wgpu::Backend::Gl {
        eframe::wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        eframe::wgpu::Limits::default()
    };
    let (device, queue) = adapter
        .request_device(&eframe::wgpu::DeviceDescriptor {
            label: Some("fogbreak-sound-ui-shared"),
            required_limits: limits,
            ..eframe::wgpu::DeviceDescriptor::default()
        })
        .await
        .map_err(|e| format!("failed to acquire shared GPU device for WgpuSetup::Existing: {e}"))?;

    let ctx = SharedWgpuContext {
        instance: instance.clone(),
        adapter: adapter.clone(),
        device: device.clone(),
        queue: queue.clone(),
    };
    SHARED_WGPU_POOL.with(|pool| {
        pool.borrow_mut().insert(key, ctx);
    });
    Ok(eframe::egui_wgpu::WgpuSetup::Existing(eframe::egui_wgpu::WgpuSetupExisting {
        instance,
        adapter,
        device,
        queue,
    }))
}

struct SliceShell {
    handle_id: String,
    shared: Rc<RefCell<SharedSoundState>>,
    fonts_installed: bool,
    theme_applied: Option<(bool, ThemePreset)>,
}

impl SliceShell {
    fn ensure_context_styling(&mut self, ctx: &egui::Context, dark: bool, preset: ThemePreset) {
        if !self.fonts_installed {
            soundcraft_ui_egui::fonts::install_definitions(ctx, fonts::definitions());
            self.fonts_installed = true;
        }
        if self.theme_applied != Some((dark, preset)) {
            theme::set_preset(ctx, preset, dark);
            self.theme_applied = Some((dark, preset));
        }
    }

    fn take_path_prompt(&self, app: &mut SoundApp, ctx: &egui::Context) {
        let purpose = match &app.dialogs.open {
            Some(Dialog::PathPrompt { cmd, .. }) => Purpose::for_command(cmd),
            _ => None,
        };
        let Some(purpose) = purpose else { return };
        app.dialogs.open = None;
        let inbox = self.shared.borrow().inbox.clone();
        let ctx_clone = ctx.clone();
        let (label, exts) = {
            let _language = localization::enter(app.ui.language);
            purpose.filter()
        };
        wasm_bindgen_futures::spawn_local(async move {
            let Some(file) = rfd::AsyncFileDialog::new().add_filter(&label, &exts).pick_file().await else {
                return;
            };
            let bytes = file.read().await;
            inbox.borrow_mut().push((purpose, file.file_name(), bytes));
            ctx_clone.request_repaint();
        });
    }

    fn take_drops(&self, app: &mut SoundApp, ctx: &egui::Context) {
        let (inbox, samples) = {
            let st = self.shared.borrow();
            (st.inbox.clone(), st.samples.clone())
        };
        for read in app.take_sample_reads() {
            let samples_clone = samples.clone();
            let ctx_clone = ctx.clone();
            wasm_bindgen_futures::spawn_local(async move {
                let bytes = read.file.bytes_async().await;
                samples_clone.borrow_mut().push((read, bytes));
                ctx_clone.request_repaint();
            });
        }
        for f in app.take_dropped_files() {
            let name = f.path().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Audio.wav".into());
            let inbox_clone = inbox.clone();
            let ctx_clone = ctx.clone();
            wasm_bindgen_futures::spawn_local(async move {
                match f.bytes_async().await {
                    Ok(bytes) => {
                        inbox_clone.borrow_mut().push((Purpose::of(&name), name, bytes));
                        ctx_clone.request_repaint();
                    }
                    Err(e) => log::error!("couldn't read dropped file {name}: {e}"),
                }
            });
        }
    }

    fn handle_import(&self, app: &mut SoundApp, purpose: Purpose, name: String, bytes: Vec<u8>) {
        let _language = localization::enter(app.ui.language);
        let e = &mut app.engine;
        let at = e.session().edit.selection.start.max(0);
        let result = match purpose {
            Purpose::Session => return soundcraft_ui_egui::dialogs::open_session_bytes(app, name, bytes),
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
        app.ui.status = result.unwrap_or_else(|err| err.to_string());
    }
}

impl eframe::App for SliceShell {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let (app_rc, bridge, inbox, samples, is_driver, is_mounted, dark, preset) = {
            let mut st = self.shared.borrow_mut();
            if let Some(entry) = st.mounts.get_mut(&self.handle_id) {
                entry.ctx = Some(ctx.clone());
            }
            let rec_state = st.registry.get(&self.handle_id).map(|r| r.state);
            let is_mounted = rec_state == Some(MountLifecycleState::Mounted);
            if is_mounted && st.active_driver.is_none() {
                st.active_driver = Some(self.handle_id.clone());
            }
            let is_driver = st.active_driver.as_deref() == Some(self.handle_id.as_str());
            (
                Rc::clone(&st.app),
                st.host_bridge.clone(),
                Rc::clone(&st.inbox),
                Rc::clone(&st.samples),
                is_driver,
                is_mounted,
                st.dark,
                st.preset,
            )
        };

        self.ensure_context_styling(ctx, dark, preset);
        if !is_mounted {
            return;
        }
        if !is_driver {
            return;
        }

        let mut app = app_rc.borrow_mut();
        self.take_drops(&mut app, ctx);
        self.take_path_prompt(&mut app, ctx);
        let pending = std::mem::take(&mut *inbox.borrow_mut());
        for (purpose, name, bytes) in pending {
            self.handle_import(&mut app, purpose, name, bytes);
        }
        let sample_reads = std::mem::take(&mut *samples.borrow_mut());
        for (read, bytes) in sample_reads {
            app.load_sample_bytes(&read, bytes);
        }
        app.logic(ctx);
        let wants_dark = !soundcraft_ui_egui::theme::wants_light(ctx, app.ui.theme);
        theme::apply_palette(ctx, wants_dark);
        bridge.pump(&mut app, ctx);
        self.take_path_prompt(&mut app, ctx);
        app.close_path(ctx);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let (app_rc, slice, isolated) = {
            let mut st = self.shared.borrow_mut();
            let rect = raw.screen_rect.unwrap_or_else(|| ctx.content_rect());
            let dpr = raw
                .viewports
                .get(&raw.viewport_id)
                .and_then(|v| v.native_pixels_per_point)
                .unwrap_or(1.0);
            if rect.width() > 0.0 && rect.height() > 0.0 {
                st.registry.resize(&self.handle_id, rect.width(), rect.height(), dpr);
            }
            let pointer_pressed = raw.events.iter().any(|ev| {
                matches!(
                    ev,
                    egui::Event::PointerButton { pressed: true, .. } | egui::Event::Touch { .. }
                )
            });
            if pointer_pressed {
                st.registry.focus_viewport(&self.handle_id);
            }
            let Some(rec) = st.registry.get(&self.handle_id).cloned() else {
                raw.events.clear();
                raw.focused = false;
                return;
            };
            if rec.state != MountLifecycleState::Mounted {
                raw.events.clear();
                raw.focused = false;
                return;
            }
            for ev in &mut raw.events {
                if let egui::Event::PointerMoved(pos) | egui::Event::PointerButton { pos, .. } = ev {
                    let (mx, my) = rec.input_map.map_pointer(pos.x, pos.y);
                    *pos = egui::pos2(mx, my);
                }
            }
            if !rec.input_map.focused {
                raw.events.retain(|ev| {
                    !matches!(ev, egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::MouseWheel { .. })
                });
                raw.focused = false;
            }
            (Rc::clone(&st.app), rec.panel_slice, !rec.input_map.focused)
        };

        if slice == PanelSlice::Full && !isolated {
            let mut app = app_rc.borrow_mut();
            app.raw_input_hook(ctx, raw);
            app.before_input(ctx);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let (app_rc, rec_opt, audio_host, dark) = {
            let st = self.shared.borrow();
            (
                Rc::clone(&st.app),
                st.registry.get(&self.handle_id).cloned(),
                st.host_bridge.audio_host_snapshot(),
                st.dark,
            )
        };
        let Some(rec) = rec_opt else {
            return;
        };
        if rec.state != MountLifecycleState::Mounted {
            return;
        }
        let mut app = app_rc.borrow_mut();
        let chrome = if rec.embedded_chrome {
            EmbeddedChrome::embedded()
        } else {
            EmbeddedChrome::standalone()
        };
        theme::apply_embedded_chrome(&mut app, chrome);
        slice_views::render_slice(&mut app, ui, rec.panel_slice, chrome.suppress_native_menus(), dark, &audio_host);
    }
}

fn configure_canvas_attributes(canvas: &HtmlCanvasElement, handle_id: &str, slice: PanelSlice, embedded: bool) {
    let _ = canvas.set_attribute("data-host", "page");
    let _ = canvas.set_attribute("data-engine", ENGINE_ID);
    let _ = canvas.set_attribute("data-iframe", "false");
    let _ = canvas.set_attribute("data-handle-id", handle_id);
    let _ = canvas.set_attribute("data-panel-slice", slice.as_str());
    let _ = canvas.set_attribute("data-embedded-chrome", if embedded { "true" } else { "false" });
    let _ = canvas.set_attribute("data-wgpu-setup", "existing");
}

async fn start_runner_on_canvas(
    shared: Rc<RefCell<SharedSoundState>>,
    handle_id: String,
    canvas: HtmlCanvasElement,
    wgpu_key: Option<String>,
    prefer_webgl: bool,
) -> Result<(), JsValue> {
    let setup = wgpu_setup_existing(&canvas, wgpu_key.as_deref(), prefer_webgl)
        .await
        .map_err(|e| JsValue::from_str(&e))?;
    let mut options = eframe::WebOptions::default();
    options.wgpu_options.wgpu_setup = setup;

    let runner = eframe::WebRunner::new();
    {
        let mut st = shared.borrow_mut();
        if let Some(entry) = st.mounts.get_mut(&handle_id) {
            entry.canvas = canvas.clone();
            entry.runner = Some(runner.clone());
        }
    }
    let shell_handle = handle_id.clone();
    let shell_shared = Rc::clone(&shared);
    runner
        .start(
            canvas,
            options,
            Box::new(move |cc| {
                soundcraft_ui_egui::framework::install_headless(&cc.egui_ctx);
                let (dark, preset) = {
                    let st = shell_shared.borrow();
                    (st.dark, st.preset)
                };
                fonts::apply_clamped_text_styles(&cc.egui_ctx);
                theme::set_preset(&cc.egui_ctx, preset, dark);
                Ok(Box::new(SliceShell {
                    handle_id: shell_handle,
                    shared: shell_shared,
                    fonts_installed: false,
                    theme_applied: None,
                }))
            }),
        )
        .await
}

fn promote_active_driver(st: &mut SharedSoundState) {
    let still_mounted = st
        .active_driver
        .as_deref()
        .is_some_and(|id| st.registry.get(id).is_some_and(|r| r.state == MountLifecycleState::Mounted));
    if still_mounted {
        return;
    }
    st.active_driver = st
        .registry
        .active_handles()
        .into_iter()
        .find(|r| r.state == MountLifecycleState::Mounted)
        .map(|r| r.handle_id.clone());
}

fn repaint_all_active(st: &SharedSoundState) {
    for entry in st.mounts.values() {
        if let Some(ctx) = &entry.ctx {
            ctx.request_repaint();
        }
    }
}

/// JS `MountHandle` returned by [`mount_canvas`], conforming to `media-runtime.ts`.
#[wasm_bindgen]
pub struct MountHandle {
    handle_id: String,
    shared: Rc<RefCell<SharedSoundState>>,
}

#[wasm_bindgen]
impl MountHandle {
    #[wasm_bindgen(getter, js_name = handleId)]
    pub fn handle_id(&self) -> String {
        self.handle_id.clone()
    }

    #[wasm_bindgen(getter, js_name = engineId)]
    pub fn engine_id(&self) -> String {
        ENGINE_ID.to_owned()
    }

    #[wasm_bindgen(getter, js_name = panelSlice)]
    pub fn panel_slice(&self) -> String {
        self.shared
            .borrow()
            .registry
            .get(&self.handle_id)
            .map_or("full", |r| r.panel_slice.as_str())
            .to_owned()
    }

    #[wasm_bindgen(getter)]
    pub fn state(&self) -> String {
        match self.shared.borrow().registry.get(&self.handle_id).map(|r| r.state) {
            Some(MountLifecycleState::Mounted) => "mounted".to_owned(),
            Some(MountLifecycleState::Parked) => "parked".to_owned(),
            _ => "disposed".to_owned(),
        }
    }

    #[wasm_bindgen(getter, js_name = wgpuSetup)]
    pub fn wgpu_setup(&self) -> String {
        "existing".to_owned()
    }

    #[wasm_bindgen(getter, js_name = requiresCoopCoep)]
    pub fn requires_coop_coep(&self) -> bool {
        REQUIRES_COOP_COEP
    }

    #[wasm_bindgen(getter, js_name = audioSampleRateHz)]
    pub fn audio_sample_rate_hz(&self) -> u32 {
        AUDIO_HOST_SAMPLE_RATE_HZ
    }

    /// Parks this canvas mount into warm state while keeping `SharedSoundState` alive.
    #[wasm_bindgen]
    pub fn park(&self) -> js_sys::Promise {
        let handle_id = self.handle_id.clone();
        let shared = Rc::clone(&self.shared);
        wasm_bindgen_futures::future_to_promise(async move {
            let runner = {
                let mut st = shared.borrow_mut();
                st.registry.park(&handle_id);
                promote_active_driver(&mut st);
                st.mounts.get_mut(&handle_id).and_then(|e| e.runner.take())
            };
            if let Some(r) = runner {
                r.destroy();
            }
            Ok(JsValue::UNDEFINED)
        })
    }

    /// Resumes a parked mount on `canvas` (or the previously mounted `<canvas>`) using `WgpuSetup::Existing`.
    #[wasm_bindgen]
    pub fn resume(&self, canvas: Option<HtmlCanvasElement>) -> js_sys::Promise {
        let handle_id = self.handle_id.clone();
        let shared = Rc::clone(&self.shared);
        wasm_bindgen_futures::future_to_promise(async move {
            let (target_canvas, wgpu_key, slice, embedded) = {
                let mut st = shared.borrow_mut();
                let Some(rec) = st.registry.get(&handle_id).cloned() else {
                    return Err(JsValue::from_str("unknown mount handle"));
                };
                if rec.state == MountLifecycleState::Disposed {
                    return Err(JsValue::from_str("cannot resume a disposed MountHandle"));
                }
                st.registry.resume(&handle_id);
                promote_active_driver(&mut st);
                let entry = st
                    .mounts
                    .get(&handle_id)
                    .ok_or_else(|| JsValue::from_str("missing mount entry"))?;
                let target = canvas.unwrap_or_else(|| entry.canvas.clone());
                (target, entry.wgpu_handle_key.clone(), rec.panel_slice, rec.embedded_chrome)
            };
            configure_canvas_attributes(&target_canvas, &handle_id, slice, embedded);
            start_runner_on_canvas(shared, handle_id, target_canvas, wgpu_key, false).await?;
            Ok(JsValue::UNDEFINED)
        })
    }

    /// Updates per-viewport pixel bounds, DPR, and `<canvas>` backing dimensions.
    #[wasm_bindgen]
    pub fn resize(&self, width_px: f32, height_px: f32, device_pixel_ratio: Option<f32>) {
        let fallback_dpr = web_sys::window().map_or(1.0_f32, |w| w.device_pixel_ratio() as f32);
        let dpr = device_pixel_ratio.filter(|d| d.is_finite() && *d > 0.0).unwrap_or(fallback_dpr);
        let mut st = self.shared.borrow_mut();
        st.registry.resize(&self.handle_id, width_px, height_px, dpr);
        if let Some(entry) = st.mounts.get(&self.handle_id) {
            if width_px.is_finite() && height_px.is_finite() && width_px > 0.0 && height_px > 0.0 {
                let pw = (width_px * dpr).round().max(1.0) as u32;
                let ph = (height_px * dpr).round().max(1.0) as u32;
                entry.canvas.set_width(pw);
                entry.canvas.set_height(ph);
                let style = entry.canvas.style();
                let _ = style.set_property("width", &format!("{width_px}px"));
                let _ = style.set_property("height", &format!("{height_px}px"));
            }
            if let Some(ctx) = &entry.ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Reassigns this mount's [`PanelSlice`] live without reloading WASM.
    #[wasm_bindgen(js_name = setPanelSlice)]
    pub fn set_panel_slice(&self, slice: &str) {
        let Some(parsed) = PanelSlice::parse(slice) else {
            log::warn!("ignoring unknown panelSlice `{slice}`");
            return;
        };
        let mut st = self.shared.borrow_mut();
        if st.registry.set_panel_slice(&self.handle_id, parsed)
            && let Some(entry) = st.mounts.get(&self.handle_id)
        {
            let _ = entry.canvas.set_attribute("data-panel-slice", parsed.as_str());
            if let Some(ctx) = &entry.ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Executes an engine/UI command against the shared `SoundApp`.
    #[wasm_bindgen]
    pub fn execute(&self, command: &str, params: JsValue) -> js_sys::Promise {
        let arg = js_to_json(&params);
        self.dispatch_method("engine.execute", json!({ "command": command, "params": arg }))
    }

    /// Invokes a HostBridge / Coastline RPC (`selection.hitTest`, `beforeStop.readbackReceipt`,
    /// `io.export`, `io.import`, `audio.attach_host`, `audio.set_host_mute`, etc.).
    #[wasm_bindgen]
    pub fn rpc(&self, method: &str, params: JsValue) -> js_sys::Promise {
        self.dispatch_method(method, js_to_json(&params))
    }

    /// Permanently disposes this mount handle and destroys its runner.
    #[wasm_bindgen]
    pub fn dispose(&self) -> js_sys::Promise {
        let handle_id = self.handle_id.clone();
        let shared = Rc::clone(&self.shared);
        wasm_bindgen_futures::future_to_promise(async move {
            let runner = {
                let mut st = shared.borrow_mut();
                st.registry.dispose(&handle_id);
                promote_active_driver(&mut st);
                st.mounts.remove(&handle_id).and_then(|e| e.runner)
            };
            if let Some(r) = runner {
                r.destroy();
            }
            Ok(JsValue::UNDEFINED)
        })
    }
}

impl MountHandle {
    fn dispatch_method(&self, method: &str, params: Value) -> js_sys::Promise {
        let (app_rc, bridge, ctx_opt, slice, input_map) = {
            let st = self.shared.borrow();
            let rec = st.registry.get(&self.handle_id);
            let slice = rec.map_or(PanelSlice::Full, |r| r.panel_slice);
            let input_map = rec.map(|r| r.input_map.clone());
            let ctx_opt = st.mounts.get(&self.handle_id).and_then(|e| e.ctx.clone());
            st.host_bridge.set_active_slice(slice, input_map.clone());
            (Rc::clone(&st.app), st.host_bridge.clone(), ctx_opt, slice, input_map)
        };

        let sync_res = {
            let mut app = app_rc.borrow_mut();
            bridge.try_dispatch_sync(&mut app, ctx_opt.as_ref(), method, params.clone(), slice, input_map.as_ref())
        };
        if let Some(result) = sync_res {
            repaint_all_active(&self.shared.borrow());
            return match result {
                Ok(val) => js_sys::Promise::resolve(&value_to_mount_js(&val)),
                Err(msg) => {
                    let err: JsValue = js_sys::Error::new(&msg).into();
                    js_sys::Promise::reject(&err)
                }
            };
        }
        bridge.enqueue_rpc(method.to_owned(), params)
    }
}

fn extract_js_prop(opts: &JsValue, camel: &str, snake: &str) -> Option<JsValue> {
    if opts.is_undefined() || opts.is_null() {
        return None;
    }
    for key in [camel, snake] {
        if let Ok(v) = js_sys::Reflect::get(opts, &JsValue::from_str(key))
            && !v.is_undefined()
            && !v.is_null()
        {
            return Some(v);
        }
    }
    None
}

struct ParsedMountRequest {
    mount_opts: MountOptions,
    empty_session: bool,
    prefer_webgl: bool,
    preset: ThemePreset,
    bus_id: Option<String>,
}

fn parse_mount_request(opts_json: &Value) -> Result<ParsedMountRequest, JsValue> {
    let requested_wgpu = opts_json
        .get("wgpuSetup")
        .or_else(|| opts_json.get("wgpu_setup"))
        .and_then(Value::as_str);
    enforce_wgpu_existing(requested_wgpu).map_err(|e| JsValue::from_str(&e))?;

    let mut mount_opts = MountOptions::from_json(opts_json);
    if mount_opts.engine_id.is_empty() {
        mount_opts.engine_id = ENGINE_ID.to_owned();
    }
    if mount_opts.audio_sample_rate_hz != AUDIO_HOST_SAMPLE_RATE_HZ {
        return Err(JsValue::from_str(&format!(
            "audioSampleRateHz must be {AUDIO_HOST_SAMPLE_RATE_HZ}, got {}",
            mount_opts.audio_sample_rate_hz
        )));
    }
    let empty_session = opts_json.get("empty").and_then(Value::as_bool).unwrap_or(false);
    let prefer_webgl = opts_json
        .get("preferredBackend")
        .and_then(Value::as_str)
        .is_some_and(|b| b.eq_ignore_ascii_case("webgl2"));
    let preset = match opts_json.get("preset").and_then(Value::as_str) {
        Some(p) => ThemePreset::parse(p).unwrap_or(theme::DEFAULT_PRESET),
        None => theme::DEFAULT_PRESET,
    };
    let bus_id = opts_json
        .get("busId")
        .or_else(|| opts_json.get("bus_id"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    Ok(ParsedMountRequest {
        mount_opts,
        empty_session,
        prefer_webgl,
        preset,
        bus_id,
    })
}

fn register_mount_entry(
    shared: &Rc<RefCell<SharedSoundState>>,
    canvas: &HtmlCanvasElement,
    req: &ParsedMountRequest,
    audio_js: Option<JsValue>,
) -> Result<String, JsValue> {
    let mut st = shared.borrow_mut();
    st.dark = req.mount_opts.dark;
    st.preset = req.preset;
    if let Some(js_handle) = audio_js {
        st.host_bridge
            .attach_js_audio_host(js_handle, req.bus_id.as_deref(), req.mount_opts.audio_host_id.as_deref())
            .map_err(|e| JsValue::from_str(&e))?;
    } else if req.mount_opts.audio_host_id.is_some() {
        let _ = st.host_bridge.try_dispatch_sync(
            &mut st.app.borrow_mut(),
            None,
            "audio.attach_host",
            json!({
                "hostId": req.mount_opts.audio_host_id,
                "sampleRateHz": req.mount_opts.audio_sample_rate_hz,
                "busId": req.bus_id.as_deref().unwrap_or("music"),
            }),
            req.mount_opts.panel_slice,
            None,
        );
    }
    let rec = st.registry.mount(&req.mount_opts);
    let w = canvas.client_width().max(0) as f32;
    let h = canvas.client_height().max(0) as f32;
    if w > 0.0 && h > 0.0 {
        st.registry.resize(&rec.handle_id, w, h, req.mount_opts.device_pixel_ratio);
    }
    st.mounts.insert(
        rec.handle_id.clone(),
        CanvasMountEntry {
            canvas: canvas.clone(),
            runner: None,
            ctx: None,
            dark: req.mount_opts.dark,
            embedded_chrome: req.mount_opts.embedded_chrome,
            wgpu_handle_key: req.mount_opts.wgpu_existing_handle.clone(),
        },
    );
    if st.active_driver.is_none() {
        st.active_driver = Some(rec.handle_id.clone());
    }
    Ok(rec.handle_id)
}

/// Mounts a `fogbreak-sound-ui` primary canvas or `SliceApp` panel slice onto `canvas`,
/// returning a Promise resolving to a [`MountHandle`].
#[wasm_bindgen]
pub fn mount_canvas(canvas: HtmlCanvasElement, opts: JsValue) -> js_sys::Promise {
    eframe::WebLogger::init(log::LevelFilter::Info).ok();
    io::set_deliver(crate::host_bridge::deliver_file);

    wasm_bindgen_futures::future_to_promise(async move {
        let opts_json = js_to_json(&opts);
        let req = parse_mount_request(&opts_json)?;
        let shared = get_or_init_shared(req.empty_session, req.mount_opts.dark, req.preset);
        let audio_js = extract_js_prop(&opts, "audioHost", "audio_host");
        let handle_id = register_mount_entry(&shared, &canvas, &req, audio_js)?;

        configure_canvas_attributes(&canvas, &handle_id, req.mount_opts.panel_slice, req.mount_opts.embedded_chrome);
        start_runner_on_canvas(
            Rc::clone(&shared),
            handle_id.clone(),
            canvas,
            req.mount_opts.wgpu_existing_handle,
            req.prefer_webgl,
        )
        .await?;

        Ok(JsValue::from(MountHandle { handle_id, shared }))
    })
}
