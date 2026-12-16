#![cfg(target_arch = "wasm32")]

use crate::project_bridge::{self, SourceCache};
use crate::slice_contract::{
    AudioHostState, SUPPORTED_SLICES, build_readback_receipt, hit_test_session, parse_hit_test_box,
};
use crate::theme;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use fogbreak_craft_mount::{AUDIO_HOST_SAMPLE_RATE_HZ, PanelSlice, REQUIRES_COOP_COEP, ViewportInputMap, WgpuSetupMode};
use js_sys::{Array, Function, JSON, Object, Promise, Reflect, Uint8Array};
use serde_json::{Value, json};
use soundcraft_engine::io::{BUNDLE_EXTENSION, Bounce, export_midi, import_audio_bytes, import_midi_bytes, session_bundle, write_file};
use soundcraft_ui_egui::theme::ThemePreset;
use soundcraft_ui_egui::{ControlRequest, MainWindow, SoundApp};
use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use web_sys::{Blob, BlobPropertyBag, CustomEvent, CustomEventInit, HtmlAnchorElement, Url};

pub const ENGINE_NAME: &str = "fogbreak-sound-ui";
pub const HOST_KEY: &str = "fogbreakSoundUiHost";
/// The `<canvas>` the studio draws in (see `index.html`).
pub const CANVAS_ID: &str = "fogbreak_canvas";

const SESSION_EXTS: &[&str] = &[BUNDLE_EXTENSION, soundcraft_model::SESSION_EXTENSION];
const MIDI_EXTS: &[&str] = &["mid", "midi", "smf"];

thread_local! {
    static CAPTURE_EXPORT: Cell<bool> = const { Cell::new(false) };
    static DOWNLOAD_ON_CAPTURE: Cell<bool> = const { Cell::new(true) };
    static CAPTURED_FILE: RefCell<Option<(String, Vec<u8>)>> = const { RefCell::new(None) };
}

struct PendingCall {
    method: String,
    params: Value,
    resolve: Function,
    reject: Function,
}

struct PendingNative {
    rx: Receiver<Value>,
    resolve: Function,
    reject: Function,
}

struct BridgeInner {
    ctx: Option<egui::Context>,
    queue: Vec<PendingCall>,
    native: Vec<PendingNative>,
    control_tx: Option<Sender<ControlRequest>>,
    ready_sent: bool,
    last_dirty: Option<bool>,
    last_rev: u64,
    /// Audio Song Studio registered once by `sourceKey`, for clips in later project loads.
    sources: SourceCache,
    /// Injected `48 kHz` `@fogbreak/audio-host` singleton worklet state.
    audio_host: AudioHostState,
    /// Optional JS handle passed from `@fogbreak/audio-host` (`opts.audioHost` or `audio.attach_host`).
    audio_host_js: Option<JsValue>,
    /// Active panel slice & viewport input map for `selection.hitTest` fallback.
    active_slice: PanelSlice,
    active_input_map: Option<ViewportInputMap>,
    /// Enforced `WgpuSetup::Existing` mode.
    wgpu_mode: WgpuSetupMode,
    /// The revision `session-changed` last reported, or a project load set without reporting.
    reported_rev: Option<u64>,
    /// A revision not yet reported, and when (egui time, seconds) it was first seen.
    change_pending: Option<(u64, f64)>,
}

impl Default for BridgeInner {
    fn default() -> Self {
        Self {
            ctx: None,
            queue: Vec::new(),
            native: Vec::new(),
            control_tx: None,
            ready_sent: false,
            last_dirty: None,
            last_rev: 0,
            sources: SourceCache::default(),
            audio_host: AudioHostState::default(),
            audio_host_js: None,
            active_slice: PanelSlice::Full,
            active_input_map: None,
            wgpu_mode: WgpuSetupMode::Existing,
            reported_rev: None,
            change_pending: None,
        }
    }
}

/// How long the session must stay unchanged before `session-changed` is sent, so a drag sends
/// one event and not one per frame.
const CHANGE_DEBOUNCE_SECS: f64 = 0.25;

#[derive(Clone)]
pub struct HostBridge {
    inner: Rc<RefCell<BridgeInner>>,
}

/// Web delivery hook installed with `soundcraft_engine::io::set_deliver`.
pub fn deliver_file(name: &str, bytes: &[u8]) -> Result<(), String> {
    let capturing = CAPTURE_EXPORT.with(Cell::get);
    let download_also = !capturing || DOWNLOAD_ON_CAPTURE.with(Cell::get);
    if capturing {
        CAPTURED_FILE.with(|slot| *slot.borrow_mut() = Some((name.to_owned(), bytes.to_vec())));
    }
    if download_also {
        emit_canvas_save_bytes(name, bytes);
        trigger_browser_download(name, bytes)?;
        emit_event(
            "save",
            &json!({
                "filename": name,
                "byteLength": bytes.len(),
            }),
        );
    }
    Ok(())
}

/// Emit the unprefixed `<canvas>` `save` CustomEvent with `{ name, format, bytes: Uint8Array }`
/// so `SoundUiCanvas` -> `save-sound-ui-file` receives the actual native session bytes.
fn emit_canvas_save_bytes(name: &str, bytes: &[u8]) {
    let ext = name
        .rsplit_once('.')
        .map(|(_, x)| x.to_ascii_lowercase())
        .filter(|x| !x.is_empty() && x.len() <= 32 && x.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
        .unwrap_or_else(|| "scraftz".to_owned());
    let detail = Object::new();
    let _ = Reflect::set(&detail, &JsValue::from_str("name"), &JsValue::from_str(name));
    let _ = Reflect::set(&detail, &JsValue::from_str("format"), &JsValue::from_str(&ext));
    let _ = Reflect::set(&detail, &JsValue::from_str("bytes"), &Uint8Array::from(bytes).into());
    emit_raw_js_event("save", &detail.into());
}

impl HostBridge {
    pub fn install(ctx: &egui::Context, control_tx: Sender<ControlRequest>) -> Self {
        let inner = Rc::new(RefCell::new(BridgeInner { ctx: Some(ctx.clone()), control_tx: Some(control_tx), ..BridgeInner::default() }));
        attach_window_api(&inner);
        Self { inner }
    }

    pub fn new_shared(control_tx: Sender<ControlRequest>) -> Self {
        let inner = Rc::new(RefCell::new(BridgeInner { control_tx: Some(control_tx), ..BridgeInner::default() }));
        attach_window_api(&inner);
        Self { inner }
    }

    pub fn set_context(&self, ctx: &egui::Context) {
        self.inner.borrow_mut().ctx = Some(ctx.clone());
    }

    pub fn attach_js_audio_host(&self, handle: JsValue, bus_id: Option<&str>, host_id: Option<&str>) -> Result<Value, String> {
        let mut params = serde_json::Map::new();
        if let Ok(sr) = Reflect::get(&handle, &JsValue::from_str("sampleRateHz"))
            && let Some(n) = sr.as_f64()
        {
            params.insert("sampleRateHz".to_owned(), json!(n.round() as u64));
        }
        if let Some(bus) = bus_id {
            params.insert("busId".to_owned(), Value::String(bus.to_owned()));
        }
        if let Some(id) = host_id {
            params.insert("hostId".to_owned(), Value::String(id.to_owned()));
        }
        let mut st = self.inner.borrow_mut();
        let status = st.audio_host.attach_from_json(&Value::Object(params))?;
        st.audio_host_js = Some(handle);
        Ok(status)
    }

    pub fn audio_host_snapshot(&self) -> AudioHostState {
        self.inner.borrow().audio_host.clone()
    }

    pub fn set_active_slice(&self, slice: PanelSlice, input_map: Option<ViewportInputMap>) {
        let mut st = self.inner.borrow_mut();
        st.active_slice = slice;
        if input_map.is_some() {
            st.active_input_map = input_map;
        }
    }

    pub fn enqueue_rpc(&self, method: String, params: Value) -> Promise {
        enqueue_promise(&self.inner, method, params)
    }

    /// Dispatches synchronous/engine/host-bridge RPCs immediately against a shared `SoundApp`,
    /// returning `None` only for frame-bound UI automation methods (`ui.click`, `ui.screenshot`, etc.).
    pub fn try_dispatch_sync(
        &self,
        app: &mut SoundApp,
        ctx_opt: Option<&egui::Context>,
        method: &str,
        params: Value,
        slice: PanelSlice,
        input_map: Option<&ViewportInputMap>,
    ) -> Option<Result<Value, String>> {
        let res = match method {
            "ping" => Ok(json!({
                "ok": true,
                "engine": ENGINE_NAME,
                "hostKey": HOST_KEY,
                "version": env!("CARGO_PKG_VERSION"),
            })),
            "engine.commands" | "commands.list" | "listCommands" => list_all_commands(app, &params),
            "commands.describe" | "command.describe" | "describeCommand" => describe_command(&params),
            "ui.embedded" | "embedded.set" | "ui.set_embedded" => handle_embedded(app, &params),
            "view.set" | "ui.view" => handle_view(app, &params),
            "plugin.handoff" | "plugins.set_handoff" => handle_plugin_handoff(app, &params),
            "plugin.handoff_decline" | "plugins.decline_handoff" => handle_plugin_handoff_decline(app, &params),
            "plugin.detail" | "plugins.detail" => handle_plugin_detail(app, &params),
            "session.load_fogbreak_json" | "project.load" | "project.load_fogbreak" => self.load_project(app, &params),
            "session.export_fogbreak_json" | "project.export" | "project.export_fogbreak" => {
                Ok(project_bridge::export_payload(&app.engine))
            }
            "audio.import_source_bytes" => self.import_source(&params),
            "audio.remove_source" => self.remove_source(&params),
            "audio.attach_host" => self.attach_audio_host(&params),
            "audio.set_host_mute" => self.set_host_mute(app, &params),
            "transport.sync" => handle_transport_sync(app, &params),
            "selection.hitTest" => self.handle_hit_test(app, &params, slice, input_map),
            "beforeStop.readbackReceipt" | "readback.receipt" => self.handle_readback_receipt(app, &params),
            m if m.starts_with("mix.") => {
                let id = if m == "mix.insert_add" { "mix.insert" } else { m };
                app.run(id, params).map_err(|e| e.to_string())
            }
            "ui.theme" | "theme.get" | "theme.set" => {
                if let Some(ctx) = ctx_opt {
                    handle_theme(app, ctx, method, &params)
                } else {
                    Ok(json!({
                        "mode": app.ui.theme.id(),
                        "embedded": app.ui.embedded_chrome,
                    }))
                }
            }
            "io.formats" => Ok(supported_formats()),
            "io.import" | "doc.open" | "file.open" | "open" => handle_import(app, &params),
            "io.export" => handle_export(app, &params),
            "doc.handoff" | "handoff.emit" => {
                let target = params.get("target").and_then(Value::as_str).unwrap_or("");
                let payload = params.get("payload").cloned().unwrap_or(Value::Null);
                emit_event("handoff", &json!({ "target": target, "payload": payload }));
                Ok(json!({ "emitted": true, "target": target }))
            }
            "engine.execute" | "command" | "execute" | "executeCommand" => {
                let cmd = params
                    .get("command")
                    .or_else(|| params.get("id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing `command`".to_owned());
                match cmd {
                    Ok(c) => {
                        let arg = params.get("params").cloned().unwrap_or_else(|| json!({}));
                        app.run(c, arg).map_err(|e| e.to_string())
                    }
                    Err(e) => Err(e),
                }
            }
            "session.inspect" | "document.inspect" | "doc.inspect" | "inspect" => {
                app.engine.execute("session.inspect", &params).map_err(|e| e.to_string())
            }
            "engine.parity" => app.engine.execute("engine.parity", &params).map_err(|e| e.to_string()),
            _ => return None,
        };
        if let Some(ctx) = ctx_opt {
            ctx.request_repaint();
        }
        Some(res)
    }

    /// Process queued JS calls, resolve completed native control replies, and emit host events.
    pub fn pump(&self, app: &mut SoundApp, ctx: &egui::Context) {
        self.mark_ready(ctx);
        self.drain_native_replies();
        let calls = {
            let mut st = self.inner.borrow_mut();
            st.ctx = Some(ctx.clone());
            std::mem::take(&mut st.queue)
        };
        for call in calls {
            self.dispatch_call(app, ctx, call);
        }
        self.drain_native_replies();
        self.emit_plugin_handoffs(app);
        self.emit_dirty_if_changed(app);
        self.emit_session_changed(app, ctx);
    }

    /// Plugin windows SoundCraft handed over (`plugin.handoff {external: true}`) go to the page as
    /// `plugin-open` events, for Song Studio to open its own plugin window over the canvas.
    fn emit_plugin_handoffs(&self, app: &mut SoundApp) {
        for (track, slot) in std::mem::take(&mut app.ui.plugin_handoff) {
            let Some(detail) = plugin_detail(app, track, slot) else { continue };
            emit_event("plugin-open", &detail);
            emit_raw_event("plugin-open", &detail);
            emit_raw_event("fogbreak-studio-plugin-open", &detail);
        }
    }

    /// Sends `session-changed {rev, dirty}` once the document has settled after an edit made in
    /// the canvas. A project load from the host moves the baseline without an event.
    fn emit_session_changed(&self, app: &SoundApp, ctx: &egui::Context) {
        let rev = app.engine.revision;
        let now = ctx.input(|i| i.time);
        let due = {
            let mut st = self.inner.borrow_mut();
            let reported = *st.reported_rev.get_or_insert(rev);
            if rev == reported {
                st.change_pending = None;
                false
            } else {
                match st.change_pending {
                    Some((pending, since)) if pending == rev => {
                        if now - since >= CHANGE_DEBOUNCE_SECS {
                            st.reported_rev = Some(rev);
                            st.change_pending = None;
                            true
                        } else {
                            false
                        }
                    }
                    _ => {
                        st.change_pending = Some((rev, now));
                        false
                    }
                }
            }
        };
        if due {
            emit_event("session-changed", &json!({ "rev": rev, "dirty": app.engine.is_dirty() }));
            emit_raw_event("session-changed", &json!({ "rev": rev, "dirty": app.engine.is_dirty() }));
        } else if self.inner.borrow().change_pending.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(CHANGE_DEBOUNCE_SECS));
        }
    }

    pub fn mark_ready(&self, ctx: &egui::Context) {
        let should_emit = {
            let mut st = self.inner.borrow_mut();
            if st.ready_sent {
                false
            } else {
                st.ready_sent = true;
                true
            }
        };
        if should_emit {
            emit_event(
                "ready",
                &json!({
                    "engine": ENGINE_NAME,
                    "hostKey": HOST_KEY,
                    "version": env!("CARGO_PKG_VERSION"),
                    "width": ctx.content_rect().width(),
                    "height": ctx.content_rect().height(),
                    "capabilities": capabilities_json(),
                }),
            );
        }
    }

    fn emit_dirty_if_changed(&self, app: &SoundApp) {
        let dirty = app.engine.is_dirty();
        let rev = app.engine.revision;
        let changed = {
            let mut st = self.inner.borrow_mut();
            if st.last_dirty != Some(dirty) || (dirty && st.last_rev != rev) {
                st.last_dirty = Some(dirty);
                st.last_rev = rev;
                true
            } else {
                false
            }
        };
        if changed {
            emit_event("dirty", &json!({ "dirty": dirty, "revision": rev }));
        }
    }

    fn drain_native_replies(&self) {
        let pending = std::mem::take(&mut self.inner.borrow_mut().native);
        let mut keep = Vec::with_capacity(pending.len());
        for item in pending {
            match item.rx.try_recv() {
                Ok(reply) => resolve_control_reply(&item.resolve, &item.reject, &reply),
                Err(std::sync::mpsc::TryRecvError::Empty) => keep.push(item),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    reject_str(&item.reject, "control channel disconnected");
                }
            }
        }
        self.inner.borrow_mut().native.extend(keep);
    }

    fn dispatch_call(&self, app: &mut SoundApp, ctx: &egui::Context, call: PendingCall) {
        let (slice, input_map) = {
            let st = self.inner.borrow();
            (st.active_slice, st.active_input_map.clone())
        };
        if let Some(result) = self.try_dispatch_sync(app, Some(ctx), &call.method, call.params.clone(), slice, input_map.as_ref()) {
            resolve_result(&call.resolve, &call.reject, result);
        } else {
            self.forward_to_sound_app(ctx, call);
        }
    }

    fn load_project(&self, app: &mut SoundApp, params: &Value) -> Result<Value, String> {
        // `{payload: {...}}`, `{json: "..."}` or the payload itself.
        let payload = match params.get("payload").or_else(|| params.get("project")) {
            Some(Value::String(text)) => serde_json::from_str(text).map_err(|e| format!("invalid project JSON: {e}"))?,
            Some(value) => value.clone(),
            None => match params.get("json") {
                Some(Value::String(text)) => serde_json::from_str(text).map_err(|e| format!("invalid project JSON: {e}"))?,
                _ => params.clone(),
            },
        };
        let _ = app.run("transport.stop", json!({}));
        let report = {
            let st = self.inner.borrow();
            project_bridge::load_payload(&mut app.engine, &payload, &st.sources)?
        };
        app.document_replaced();
        // The load is the host's own change: report later edits only.
        {
            let mut st = self.inner.borrow_mut();
            st.reported_rev = Some(app.engine.revision);
            st.change_pending = None;
        }
        let report = serde_json::to_value(&report).map_err(|e| e.to_string())?;
        emit_event("open", &json!({ "name": app.engine.session().name, "projectBridge": true, "report": report }));
        Ok(json!({ "ok": true, "rev": app.engine.revision, "report": report }))
    }

    fn import_source(&self, params: &Value) -> Result<Value, String> {
        let key = params
            .get("sourceKey")
            .or_else(|| params.get("key"))
            .and_then(Value::as_str)
            .filter(|k| !k.is_empty())
            .ok_or("missing `sourceKey`")?
            .to_owned();
        let name = params.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or(&key).to_owned();
        let bytes = decode_import_bytes(params, &name)?;
        let byte_length = bytes.len();
        let mut st = self.inner.borrow_mut();
        let replaced = st.sources.contains(&key);
        st.sources.insert(key.clone(), name, bytes);
        Ok(json!({ "ok": true, "sourceKey": key, "byteLength": byte_length, "replaced": replaced, "sources": st.sources.len() }))
    }

    /// Forgets a registered source (`audio.remove_source {sourceKey}`); loaded clips keep theirs.
    fn remove_source(&self, params: &Value) -> Result<Value, String> {
        let key = params.get("sourceKey").or_else(|| params.get("key")).and_then(Value::as_str).ok_or("missing `sourceKey`")?;
        let mut st = self.inner.borrow_mut();
        let removed = st.sources.remove(key);
        Ok(json!({ "removed": removed, "sources": st.sources.len(), "empty": st.sources.is_empty() }))
    }

    /// Attaches the injected `48 kHz` `@fogbreak/audio-host` worklet descriptor without creating any standalone audio context.
    fn attach_audio_host(&self, params: &Value) -> Result<Value, String> {
        self.inner.borrow_mut().audio_host.attach_from_json(params)
    }

    fn handle_hit_test(
        &self,
        app: &SoundApp,
        params: &Value,
        slice: PanelSlice,
        input_map: Option<&ViewportInputMap>,
    ) -> Result<Value, String> {
        let query = parse_hit_test_box(params, input_map, slice);
        let result = hit_test_session(
            app.engine.session(),
            slice,
            &query,
            &app.edit_layout.rows,
            app.edit_layout.timeline,
        );
        serde_json::to_value(&result).map_err(|e| e.to_string())
    }

    fn handle_readback_receipt(&self, app: &SoundApp, params: &Value) -> Result<Value, String> {
        let verb = params.get("verb").and_then(Value::as_str).unwrap_or("beforeStop");
        let st = self.inner.borrow();
        let has_rogue = app.player.as_ref().is_some_and(|p| !p.silent);
        let receipt = build_readback_receipt(&app.engine, &st.audio_host, has_rogue, st.wgpu_mode, verb);
        serde_json::to_value(&receipt).map_err(|e| e.to_string())
    }

    /// Releases the audio output (`muted: true`) on the injected `@fogbreak/audio-host` handle.
    fn set_host_mute(&self, _app: &mut SoundApp, params: &Value) -> Result<Value, String> {
        let muted = params.get("muted").and_then(Value::as_bool).ok_or("missing `muted`")?;
        let mut st = self.inner.borrow_mut();
        if let Some(js_host) = &st.audio_host_js
            && let Ok(func_val) = Reflect::get(js_host, &JsValue::from_str("setBusMuted"))
            && let Ok(func) = func_val.dyn_into::<Function>()
        {
            let bus = JsValue::from_str(&st.audio_host.bus_id);
            let _ = func.call2(js_host, &bus, &JsValue::from_bool(muted));
        }
        Ok(st.audio_host.set_muted(muted))
    }

    fn forward_to_sound_app(&self, ctx: &egui::Context, call: PendingCall) {
        let Some(tx) = self.inner.borrow().control_tx.clone() else {
            reject_str(&call.reject, "control channel unavailable");
            return;
        };
        let (method, params) = normalize_native_method(&call.method, call.params);
        let (req, rx) = ControlRequest::new(method, params);
        if tx.send(req).is_err() {
            reject_str(&call.reject, "control channel closed");
            return;
        }
        self.inner.borrow_mut().native.push(PendingNative { rx, resolve: call.resolve, reject: call.reject });
        ctx.request_repaint();
    }
}

fn normalize_native_method(method: &str, params: Value) -> (String, Value) {
    match method {
        "doc.inspect" | "inspect" => ("session.inspect".to_owned(), params),
        "execute" | "executeCommand" => ("engine.execute".to_owned(), params),
        _ if is_known_native_method(method) => (method.to_owned(), params),
        _ => ("engine.execute".to_owned(), json!({ "command": method, "params": params })),
    }
}

fn is_known_native_method(method: &str) -> bool {
    matches!(
        method,
        "engine.execute"
            | "command"
            | "engine.parity"
            | "session.inspect"
            | "document.inspect"
            | "ui.inspect"
            | "ui.menu.list"
            | "ui.menu.invoke"
            | "ui.set"
            | "ui.click"
            | "ui.move"
            | "ui.drag"
            | "ui.scroll"
            | "ui.zoom"
            | "ui.key"
            | "ui.text"
            | "ui.screenshot"
            | "app.quit"
    )
}

fn list_all_commands(app: &mut SoundApp, params: &Value) -> Result<Value, String> {
    let filter = params.get("filter").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let query = match filter {
        Some(f) => json!({ "filter": f }),
        None => json!({}),
    };
    let mut list = app.engine.execute("engine.commands", &query).map_err(|e| e.to_string())?;
    let filter_lower = filter.map(str::to_ascii_lowercase);
    if let Some(arr) = list.as_array_mut() {
        for (id, label, menu, shortcut) in soundcraft_ui_egui::menus::UI_COMMANDS {
            if matches_filter(filter_lower.as_deref(), id, label, menu) {
                arr.push(json!({
                    "id": id,
                    "label": label,
                    "menu": menu,
                    "shortcut": shortcut,
                    "enabled": true,
                    "params": "{}",
                }));
            }
        }
        for (id, label) in HOST_BRIDGE_COMMANDS {
            if matches_filter(filter_lower.as_deref(), id, label, "Host Bridge") {
                arr.push(json!({
                    "id": id,
                    "label": label,
                    "menu": "Host Bridge",
                    "shortcut": Value::Null,
                    "enabled": true,
                    "params": "{}",
                }));
            }
        }
    }
    Ok(list)
}

fn matches_filter(filter: Option<&str>, id: &str, label: &str, menu: &str) -> bool {
    let Some(f) = filter else { return true };
    id.to_ascii_lowercase().contains(f) || label.to_ascii_lowercase().contains(f) || menu.to_ascii_lowercase().contains(f)
}

fn describe_command(params: &Value) -> Result<Value, String> {
    let id = params
        .get("id")
        .or_else(|| params.get("command"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing `id`".to_owned())?;

    if let Some(spec) = soundcraft_engine::find_command(id) {
        return Ok(json!({
            "id": spec.id,
            "label": spec.label,
            "menu": spec.menu,
            "shortcut": spec.shortcut,
            "params": spec.params,
        }));
    }
    if let Some((cmd_id, label, menu, shortcut)) = soundcraft_ui_egui::menus::UI_COMMANDS.iter().find(|c| c.0 == id) {
        return Ok(json!({
            "id": cmd_id,
            "label": label,
            "menu": menu,
            "shortcut": shortcut,
            "params": "{}",
        }));
    }
    if let Some((cmd_id, label)) = HOST_BRIDGE_COMMANDS.iter().find(|c| c.0 == id) {
        return Ok(json!({
            "id": cmd_id,
            "label": label,
            "menu": "Host Bridge",
            "shortcut": Value::Null,
            "params": "{}",
        }));
    }
    Err(format!("unknown command `{id}`"))
}

const HOST_BRIDGE_COMMANDS: &[(&str, &str)] = &[
    ("io.formats", "List Supported Import/Export Formats"),
    ("io.import", "Import Session, Audio, or MIDI Bytes"),
    ("io.export", "Export Session Bundle, Audio, MIDI, or Score"),
    ("doc.handoff", "Emit Cross-App Handoff Event"),
    ("commands.describe", "Describe Command Metadata"),
    ("theme.set", "Set Theme Mode, Preset and Embedded Frame"),
    ("theme.get", "Report Theme Mode, Preset and Embedded Frame"),
    ("view.set", "Switch View (edit, mix, midi, score, video, surround, audio-health)"),
    ("plugin.handoff", "Hand Selected Plugin Windows to the Host (native fallback)"),
    ("plugin.handoff_decline", "Return a Handed-Over Plugin Window to SoundCraft"),
    ("plugin.detail", "Read a Slot's Plugin, Preset, Bypass and Parameters"),
    ("ui.embedded", "Embedded Frame (Hide Menu and Status Bars)"),
    ("ui.set_embedded", "Embedded Frame (alias of ui.embedded)"),
    ("plugins.set_handoff", "Hand Plugin Windows to the Host (alias of plugin.handoff)"),
    ("project.load_fogbreak", "Load Song Studio Project JSON (alias)"),
    ("project.export_fogbreak", "Export Song Studio Project JSON (alias)"),
    ("session.load_fogbreak_json", "Load Song Studio Project JSON"),
    ("session.export_fogbreak_json", "Export Song Studio Project JSON"),
    ("audio.attach_host", "Attach 48 kHz @fogbreak/audio-host Singleton Handle"),
    ("audio.import_source_bytes", "Register Audio Source Bytes"),
    ("audio.remove_source", "Forget a Registered Audio Source"),
    ("audio.set_host_mute", "Release or Take Back Audio Output"),
    ("transport.sync", "Follow the Host Transport"),
    ("selection.hitTest", "Box-Draw Hit Test Across Tracks, Clips, Notes, Analyzer, and Synth"),
    ("beforeStop.readbackReceipt", "Emit BeforeStop ReadbackVerifiedReceipt"),
];

fn capabilities_json() -> Value {
    let slices: Vec<&str> = SUPPORTED_SLICES.iter().map(PanelSlice::as_str).collect();
    json!({
        "projectBridge": true,
        "embeddedChrome": true,
        "songStudioPreset": true,
        "pluginHandoff": true,
        "viewSet": true,
        "hostMute": true,
        "audioHost48kHz": AUDIO_HOST_SAMPLE_RATE_HZ,
        "multiMount": true,
        "wgpuSetup": "existing",
        "requiresCoopCoep": REQUIRES_COOP_COEP,
        "panelSlices": slices,
        "selectionHitTest": true,
        "readbackReceipt": true,
        "transportSync": true,
        "execute": true,
        "commands": true,
        "listCommands": true,
        "describeCommand": true,
        "docInspect": true,
        "uiInspect": true,
        "screenshot": true,
        "open": true,
        "theme": true,
        "io": true,
    })
}

fn theme_state(app: &SoundApp, ctx: &egui::Context) -> Value {
    let light = soundcraft_ui_egui::theme::wants_light(ctx, app.ui.theme);
    json!({
        "mode": app.ui.theme.id(),
        "theme": if light { "light" } else { "dark" },
        "dark": !light,
        "preset": soundcraft_ui_egui::theme::current_preset().id(),
        "embedded": app.ui.embedded_chrome,
    })
}

fn handle_theme(app: &mut SoundApp, ctx: &egui::Context, method: &str, params: &Value) -> Result<Value, String> {
    let changes = ["mode", "dark", "preset", "embedded"].iter().any(|k| params.get(*k).is_some());
    if method == "theme.get" || !changes {
        return Ok(theme_state(app, ctx));
    }
    // Validate everything before changing anything.
    let preset = match params.get("preset") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let id = v.as_str().ok_or("`preset` must be a string")?;
            Some(ThemePreset::parse(id).ok_or_else(|| format!("unknown preset `{id}` (soundcraft, song-studio)"))?)
        }
    };
    let embedded = match params.get("embedded") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_bool().ok_or("`embedded` must be true or false")?),
    };
    let mode = if let Some(dark) = params.get("dark").and_then(Value::as_bool) {
        Some(json!({ "mode": if dark { "dark" } else { "light" } }))
    } else {
        params.get("mode").filter(|m| !m.is_null()).map(|m| json!({ "mode": m }))
    };
    if let Some(mode) = mode {
        app.run("ui.theme", mode).map_err(|e| e.to_string())?;
    }
    if let Some(embedded) = embedded {
        app.ui.embedded_chrome = embedded;
    }
    let light = soundcraft_ui_egui::theme::wants_light(ctx, app.ui.theme);
    theme::set_preset(ctx, preset.unwrap_or_else(soundcraft_ui_egui::theme::current_preset), !light);
    ctx.request_repaint();
    let payload = theme_state(app, ctx);
    emit_event("theme", &payload);
    Ok(payload)
}

fn handle_embedded(app: &mut SoundApp, params: &Value) -> Result<Value, String> {
    if let Some(v) = params.get("enabled").or_else(|| params.get("embedded")) {
        app.ui.embedded_chrome = v.as_bool().ok_or("`enabled` must be true or false")?;
    }
    Ok(json!({ "enabled": app.ui.embedded_chrome }))
}

/// `view.set {mode, mixSeparate?}`: brings the asked-for view to the front.
fn handle_view(app: &mut SoundApp, params: &Value) -> Result<Value, String> {
    let mode = params.get("mode").or_else(|| params.get("view")).and_then(Value::as_str).ok_or("missing `mode`")?;
    let mix_separate = params.get("mixSeparate").and_then(Value::as_bool);
    let ui = &mut app.ui;
    match mode {
        "edit" => {
            ui.window = MainWindow::Edit;
            if mix_separate == Some(false) {
                ui.mix_separate = false;
            }
        }
        "mix" => {
            if mix_separate == Some(true) {
                ui.mix_separate = true;
            } else {
                ui.mix_separate = false;
                ui.window = MainWindow::Mix;
            }
        }
        "midi" => {
            if !ui.mix_separate {
                ui.window = MainWindow::Edit;
            }
            ui.show_midi_editor = true;
        }
        "score" => ui.show_score = true,
        "video" => ui.show_video = true,
        "surround" => app.extra.show_renderer = true,
        "audio-health" => {
            app.audio_health_report = None;
            ui.show_audio_health = true;
        }
        other => return Err(format!("unknown view `{other}` (edit, mix, midi, score, video, surround, audio-health)")),
    }
    let window = if app.ui.mix_separate { MainWindow::Edit } else { app.ui.window };
    let payload = json!({
        "mode": mode,
        "window": if window == MainWindow::Mix { "mix" } else { "edit" },
        "mixSeparate": app.ui.mix_separate,
    });
    emit_event("view", &payload);
    Ok(payload)
}

/// `plugin.handoff {external, allow?}`: whether Song Studio draws plugin windows, selectively.
/// Only plugins [`soundcraft_ui_egui::panels::wants_host_window`] picks (Dream Theater instruments
/// and racks, OSS / WAM / Faust / desktop-bridged plugins, plugins SoundCraft cannot draw, plus
/// any `allow` prefixes) are handed over; the built-in DSP editors and the Sampler stay native.
fn handle_plugin_handoff(app: &mut SoundApp, params: &Value) -> Result<Value, String> {
    if let Some(v) = params.get("external").or_else(|| params.get("enabled")) {
        let external = v.as_bool().ok_or("`external` must be true or false")?;
        app.ui.external_plugin_windows = external;
        if !external {
            app.ui.plugin_handoff.clear();
            app.ui.plugin_handoff_declined.clear();
        }
    }
    if let Some(allow) = params.get("allow") {
        let list = allow.as_array().ok_or("`allow` must be a list of plugin-id prefixes")?;
        let mut prefixes = Vec::with_capacity(list.len());
        for item in list {
            let prefix = item.as_str().ok_or("`allow` entries must be strings")?.trim();
            if !prefix.is_empty() && prefix != soundcraft_ui_egui::sampler_window::SAMPLER {
                prefixes.push(prefix.to_owned());
            }
        }
        app.ui.plugin_handoff_allow = prefixes;
    }
    Ok(json!({
        "external": app.ui.external_plugin_windows,
        "selective": true,
        "defaultPrefixes": soundcraft_ui_egui::panels::DEFAULT_HANDOFF_PREFIXES,
        "allow": app.ui.plugin_handoff_allow,
        "native": ["sampler", "builtin-dsp", "audiosuite", "score", "video", "color-palette", "surround"],
    }))
}

/// The (track, slot) a host plugin call names: `numericTrackId` (or `track`) from `plugin-open`,
/// and `slot`, or `kind: "instrument"` / `instrument: true` / `slotIndex: "instrument"`.
fn plugin_request(params: &Value) -> Result<(soundcraft_model::TrackId, usize), String> {
    let track = params
        .get("numericTrackId")
        .or_else(|| params.get("track"))
        .and_then(Value::as_u64)
        .ok_or("`numericTrackId` (the numeric track id from plugin-open) is required")?;
    let instrument = params.get("instrument").and_then(Value::as_bool) == Some(true)
        || params.get("kind").and_then(Value::as_str) == Some("instrument")
        || params.get("slotIndex").and_then(Value::as_str) == Some("instrument");
    let slot = if instrument {
        soundcraft_mix::INSTRUMENT_SLOT
    } else {
        let raw = params.get("slot").and_then(Value::as_u64).ok_or("`slot` is required for an insert")?;
        usize::try_from(raw).map_err(|_| "`slot` is out of range".to_owned())?
    };
    Ok((soundcraft_model::TrackId(track), slot))
}

/// `plugin.handoff_decline {numericTrackId|track, slot|kind, reopen?}`: the host could not draw a
/// handed-over window (no panel for that plugin, or it failed to load), so SoundCraft draws it
/// natively from now on: the automatic native fallback.
fn handle_plugin_handoff_decline(app: &mut SoundApp, params: &Value) -> Result<Value, String> {
    let request = plugin_request(params)?;
    app.ui.plugin_handoff.retain(|r| *r != request);
    if !app.ui.plugin_handoff_declined.contains(&request) {
        app.ui.plugin_handoff_declined.push(request);
    }
    let reopen = params.get("reopen").and_then(Value::as_bool).unwrap_or(true);
    if reopen && !app.ui.plugin_windows.contains(&request) {
        app.ui.plugin_windows.push(request);
    }
    Ok(json!({ "declined": true, "numericTrackId": request.0.0, "native": reopen }))
}

/// `plugin.detail {numericTrackId|track, slot|kind}`: the slot's current plugin, preset, bypass
/// and parameter values, so the host's window reads back what the session holds.
fn handle_plugin_detail(app: &SoundApp, params: &Value) -> Result<Value, String> {
    let (track, slot) = plugin_request(params)?;
    plugin_detail(app, track, slot).ok_or_else(|| "That slot has no plugin.".to_owned())
}

fn plugin_detail(app: &SoundApp, track: soundcraft_model::TrackId, slot: usize) -> Option<Value> {
    let session = app.engine.session();
    let index = session.track_index(track)?;
    let t = session.track(track)?;
    let instrument = slot == soundcraft_mix::INSTRUMENT_SLOT;
    let insert = if instrument { t.instrument.as_ref() } else { t.mixer.inserts.get(slot).and_then(Option::as_ref) }?;
    // Stable across reloads: Song Studio's track id, the slot and the plugin id.
    let place = if instrument { "instrument".to_owned() } else { slot.to_string() };
    let instance_id = format!("{}:{place}:{}", project_bridge::track_external_id(session, track.0), insert.plugin);
    Some(json!({
        "trackIndex": index,
        // Song Studio's own (string) id when the track came from it, else the model id as text.
        "trackId": project_bridge::track_external_id(session, track.0),
        "numericTrackId": track.0,
        "trackName": t.name,
        "kind": if instrument { "instrument" } else { "insert" },
        "slot": if instrument { 0 } else { slot },
        "plugin": insert.plugin,
        "slotIndex": if instrument { json!("instrument") } else { json!(slot) },
        "instrument": instrument,
        "pluginId": insert.plugin,
        "bypassed": insert.bypass,
        "preset": insert.preset,
        "params": insert.params,
        "handoff": "host",
        "stableInstanceId": instance_id,
    }))
}

/// `transport.sync {playing?, beat?, loop?, loopStartBeat?, loopEndBeat?}`: follows Song Studio's
/// transport, in beats of this session's tempo map.
fn handle_transport_sync(app: &mut SoundApp, params: &Value) -> Result<Value, String> {
    let beat = params.get("beat").and_then(Value::as_f64);
    let at = beat.map(|b| project_bridge::beat_to_samples(app.engine.session(), b));
    if let Some(looped) = params.get("loop").and_then(Value::as_bool) {
        app.run("options.loop_playback", json!({ "value": looped })).map_err(|e| e.to_string())?;
    }
    let loop_start = params.get("loopStartBeat").and_then(Value::as_f64);
    let loop_end = params.get("loopEndBeat").and_then(Value::as_f64);
    if let (Some(a), Some(b)) = (loop_start, loop_end)
        && b > a
    {
        let s = app.engine.session();
        let (start, end) = (project_bridge::beat_to_samples(s, a), project_bridge::beat_to_samples(s, b));
        app.engine.session_mut().edit.selection = soundcraft_time::Range::new(start, end);
    }
    match params.get("playing").and_then(Value::as_bool) {
        Some(true) => {
            let p = at.map_or_else(|| json!({}), |at| json!({ "from": at }));
            app.run("transport.play", p).map_err(|e| e.to_string())?;
        }
        Some(false) => {
            app.run("transport.stop", json!({})).map_err(|e| e.to_string())?;
            if let Some(at) = at {
                app.run("transport.locate", json!({ "at": at })).map_err(|e| e.to_string())?;
            }
        }
        None => {
            if let Some(at) = at {
                app.run("transport.locate", json!({ "at": at })).map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(json!({ "ok": true, "beat": beat, "samples": at }))
}

fn supported_formats() -> Value {
    json!({
        "open": [BUNDLE_EXTENSION, soundcraft_model::SESSION_EXTENSION, "mid", "midi", "smf", "wav", "flac", "aiff"],
        "export": [BUNDLE_EXTENSION, "wav", "flac", "aiff", "mid", "musicxml", "svg"],
        "sessionImport": [BUNDLE_EXTENSION, soundcraft_model::SESSION_EXTENSION],
        "sessionExport": [BUNDLE_EXTENSION],
        "audioImport": craft_audio::DECODE_EXTENSIONS,
        "audioExport": ["wav", "flac", "aiff"],
        "midiImport": MIDI_EXTS,
        "midiExport": ["mid"],
        "scoreExport": ["musicxml", "svg"],
    })
}

fn decode_import_bytes(params: &Value, name: &str) -> Result<Vec<u8>, String> {
    if let Some(b64) = params.get("bytes_base64").or_else(|| params.get("base64")).and_then(Value::as_str) {
        return STANDARD.decode(b64.trim()).map_err(|e| format!("invalid base64: {e}"));
    }
    if let Some(text) = params.get("text").and_then(Value::as_str) {
        return Ok(text.as_bytes().to_vec());
    }
    if let Some(arr) = params.get("bytes").and_then(Value::as_array) {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let n = item.as_u64().and_then(|v| u8::try_from(v).ok()).ok_or_else(|| "byte value out of range".to_owned())?;
            out.push(n);
        }
        return Ok(out);
    }
    if let Some(data) = params.get("data").and_then(Value::as_str) {
        let ext = name.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
        if ext == soundcraft_model::SESSION_EXTENSION && data.trim_start().starts_with('{') {
            return Ok(data.as_bytes().to_vec());
        }
        return STANDARD.decode(data.trim()).map_err(|e| format!("invalid base64 data: {e}"));
    }
    Err("expected `bytes_base64`, `bytes`, `text`, or `data`".to_owned())
}

fn handle_import(app: &mut SoundApp, params: &Value) -> Result<Value, String> {
    let name = params.get("name").or_else(|| params.get("filename")).and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("import.bin");
    let bytes = decode_import_bytes(params, name)?;
    let ext = name.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
    let kind = params.get("kind").and_then(Value::as_str).unwrap_or_else(|| {
        if SESSION_EXTS.contains(&ext.as_str()) || bytes.starts_with(b"PK\x03\x04") {
            "session"
        } else if MIDI_EXTS.contains(&ext.as_str()) {
            "midi"
        } else {
            "audio"
        }
    });

    match kind {
        "session" => import_session_now(app, name, &bytes),
        "midi" => import_midi_now(app, name, &bytes),
        "audio" => import_audio_now(app, name, &bytes),
        other => Err(format!("unsupported import kind `{other}`")),
    }
}

fn import_session_now(app: &mut SoundApp, name: &str, bytes: &[u8]) -> Result<Value, String> {
    let _ = app.run("transport.stop", json!({}));
    let missing = soundcraft_engine::io::open_session_bytes(&mut app.engine, name, bytes).map_err(|e| e.to_string())?;
    app.document_replaced();
    emit_event("open", &json!({ "name": name, "missing": missing }));
    Ok(json!({ "kind": "session", "name": name, "missing": missing }))
}

fn import_midi_now(app: &mut SoundApp, name: &str, bytes: &[u8]) -> Result<Value, String> {
    let at = app.engine.session().edit.selection.start.max(0);
    let before = app.engine.session_arc();
    let tracks = import_midi_bytes(&mut app.engine, bytes, at, true).map_err(|e| e.to_string())?;
    app.engine.push_undo("Import MIDI", before);
    Ok(json!({ "kind": "midi", "name": name, "tracks": tracks.len() }))
}

fn import_audio_now(app: &mut SoundApp, name: &str, bytes: &[u8]) -> Result<Value, String> {
    let at = app.engine.session().edit.selection.start.max(0);
    let before = app.engine.session_arc();
    let result = import_audio_bytes(&mut app.engine, name, bytes, None, None, at).map_err(|e| e.to_string())?;
    app.engine.push_undo("Import Audio", before);
    Ok(json!({ "kind": "audio", "name": name, "imported": result }))
}

fn handle_export(app: &mut SoundApp, params: &Value) -> Result<Value, String> {
    let format_raw = params.get("format").and_then(Value::as_str).unwrap_or(BUNDLE_EXTENSION);
    let fmt = format_raw.trim().trim_start_matches('.').to_ascii_lowercase();
    let base = sanitize_base_name(&app.engine.session().name);
    let download = params.get("download").and_then(Value::as_bool).unwrap_or(false);
    let custom_name = params.get("name").or_else(|| params.get("filename")).and_then(Value::as_str).map(str::to_owned);

    match fmt.as_str() {
        "scraftz" => export_bundle(app, custom_name.unwrap_or_else(|| format!("{base}.{BUNDLE_EXTENSION}")), download),
        "mid" | "midi" => export_midi_file(app, custom_name.unwrap_or_else(|| format!("{base}.mid")), download),
        "musicxml" | "svg" => export_score_file(app, &fmt, custom_name.unwrap_or_else(|| format!("{base}.{fmt}")), download),
        _ => export_audio_bounce(app, params, &fmt, custom_name.unwrap_or_else(|| format!("{base}.{fmt}")), download),
    }
}

fn export_bundle(app: &SoundApp, name: String, download: bool) -> Result<Value, String> {
    let (bytes, _) = session_bundle(app.engine.session()).map_err(|e| e.to_string())?;
    if download {
        write_file(&name, &bytes).map_err(|e| e.to_string())?;
    }
    Ok(json!({
        "ok": true,
        "format": BUNDLE_EXTENSION,
        "name": name,
        "mime": "application/zip",
        "byteLength": bytes.len(),
        "bytes_base64": STANDARD.encode(&bytes),
    }))
}

fn export_midi_file(app: &SoundApp, name: String, download: bool) -> Result<Value, String> {
    let bytes = export_midi(&app.engine, None).map_err(|e| e.to_string())?;
    if download {
        write_file(&name, &bytes).map_err(|e| e.to_string())?;
    }
    Ok(json!({
        "ok": true,
        "format": "mid",
        "name": name,
        "mime": "audio/midi",
        "byteLength": bytes.len(),
        "bytes_base64": STANDARD.encode(&bytes),
    }))
}

fn export_score_file(app: &mut SoundApp, fmt: &str, name: String, download: bool) -> Result<Value, String> {
    let cmd = if fmt == "svg" { "file.export_score_svg" } else { "file.export_score_musicxml" };
    let mime = if fmt == "svg" { "image/svg+xml" } else { "application/vnd.recordare.musicxml+xml" };
    let (_, bytes) =
        run_with_captured_delivery(download, || app.engine.execute(cmd, &json!({ "path": &name })).map(|_| ()).map_err(|e| e.to_string()))?;
    Ok(json!({
        "ok": true,
        "format": fmt,
        "name": name,
        "mime": mime,
        "byteLength": bytes.len(),
        "bytes_base64": STANDARD.encode(&bytes),
    }))
}

fn export_audio_bounce(app: &SoundApp, params: &Value, fmt: &str, name: String, download: bool) -> Result<Value, String> {
    let format = craft_audio::encode_format_for(fmt).ok_or_else(|| format!("unsupported export format `{fmt}`"))?;
    let bit_depth = match params.get("bit_depth").and_then(Value::as_str) {
        Some("16") => craft_audio::BitDepth::Int16,
        Some("32") | Some("32f") => craft_audio::BitDepth::Float32,
        _ => craft_audio::BitDepth::Int24,
    };
    let dither = params.get("dither").and_then(Value::as_bool).unwrap_or(true);
    let normalize = params.get("normalize").and_then(Value::as_bool).unwrap_or(false);
    let fold = params.get("fold_down").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("stereo"));
    let opts = craft_audio::EncodeOptions::new(format).with_bit_depth(bit_depth).with_dither(dither);
    let end = app.engine.session().content_end().max(1);
    let range = soundcraft_time::Range::new(0, end);
    let (delivered_name, bytes) = run_with_captured_delivery(download, || {
        Bounce::new(app.engine.session_arc(), Path::new(&name), range, &opts, None, normalize, fold)
            .and_then(Bounce::run)
            .map(|_| ())
            .map_err(|e| e.to_string())
    })?;
    Ok(json!({
        "ok": true,
        "format": fmt,
        "name": delivered_name,
        "mime": format.mime_type(),
        "byteLength": bytes.len(),
        "bytes_base64": STANDARD.encode(&bytes),
    }))
}

fn run_with_captured_delivery(download: bool, f: impl FnOnce() -> Result<(), String>) -> Result<(String, Vec<u8>), String> {
    CAPTURE_EXPORT.with(|c| c.set(true));
    DOWNLOAD_ON_CAPTURE.with(|d| d.set(download));
    CAPTURED_FILE.with(|slot| *slot.borrow_mut() = None);
    let res = f();
    CAPTURE_EXPORT.with(|c| c.set(false));
    DOWNLOAD_ON_CAPTURE.with(|d| d.set(true));
    res?;
    CAPTURED_FILE.with(|slot| slot.borrow_mut().take()).ok_or_else(|| "export completed without output bytes".to_owned())
}

fn sanitize_base_name(raw: &str) -> String {
    let cleaned = soundcraft_engine::io::sanitize_name(raw);
    if cleaned.trim().is_empty() { "Untitled".to_owned() } else { cleaned }
}

fn attach_window_api(inner: &Rc<RefCell<BridgeInner>>) {
    let Some(window) = web_sys::window() else { return };
    let host = Object::new();
    let _ = Reflect::set(&host, &JsValue::from_str("engine"), &JsValue::from_str(ENGINE_NAME));
    let _ = Reflect::set(&host, &JsValue::from_str("hostKey"), &JsValue::from_str(HOST_KEY));
    let _ = Reflect::set(&host, &JsValue::from_str("version"), &JsValue::from_str(env!("CARGO_PKG_VERSION")));
    let _ = Reflect::set(&host, &JsValue::from_str("capabilities"), &json_to_js(&capabilities_json()));

    bind_request(&host, inner);
    bind_execute(&host, "execute", inner);
    bind_execute(&host, "executeCommand", inner);
    bind_filter_method(&host, "commands", "engine.commands", inner);
    bind_filter_method(&host, "listCommands", "engine.commands", inner);
    bind_single_arg(&host, "describeCommand", "commands.describe", "id", inner);
    bind_detail_method(&host, "docInspect", "session.inspect", inner);
    bind_detail_method(&host, "inspect", "session.inspect", inner);
    bind_no_arg(&host, "uiInspect", "ui.inspect", inner);
    bind_no_arg(&host, "screenshot", "ui.screenshot", inner);
    bind_open(&host, inner);
    bind_handoff(&host, inner);
    bind_theme_arg(&host, "setTheme", inner);
    bind_view(&host, inner);
    bind_flag(&host, "setPluginHandoff", "plugin.handoff", "external", inner);
    bind_flag(&host, "setEmbedded", "ui.embedded", "enabled", inner);
    bind_flag(&host, "setHostMute", "audio.set_host_mute", "muted", inner);
    bind_object_method(&host, "loadProjectJson", "session.load_fogbreak_json", "payload", inner);
    bind_no_arg(&host, "exportProjectJson", "session.export_fogbreak_json", inner);
    bind_object_method(&host, "syncTransport", "transport.sync", "beat", inner);
    bind_import_source(&host, inner);

    let theme_obj = build_theme_object(inner);
    let _ = Reflect::set(&host, &JsValue::from_str("theme"), &theme_obj);

    let io_obj = build_io_object(inner);
    let _ = Reflect::set(&host, &JsValue::from_str("io"), &io_obj);

    let _ = Reflect::set(&window, &JsValue::from_str(HOST_KEY), &host);
}

fn build_theme_object(inner: &Rc<RefCell<BridgeInner>>) -> Object {
    let obj = Object::new();
    bind_no_arg(&obj, "get", "theme.get", inner);
    bind_theme_arg(&obj, "set", inner);
    obj
}

fn build_io_object(inner: &Rc<RefCell<BridgeInner>>) -> Object {
    let obj = Object::new();
    bind_no_arg(&obj, "formats", "io.formats", inner);

    let imp_state = inner.clone();
    let imp_cb = Closure::<dyn FnMut(JsValue, JsValue) -> Promise>::new(move |arg0: JsValue, arg1: JsValue| {
        let params = parse_io_import_args(&arg0, &arg1);
        enqueue_promise(&imp_state, "io.import".to_owned(), params)
    });
    let _ = Reflect::set(&obj, &JsValue::from_str("import"), imp_cb.as_ref());
    imp_cb.forget();

    let exp_state = inner.clone();
    let exp_cb = Closure::<dyn FnMut(JsValue, JsValue) -> Promise>::new(move |arg0: JsValue, arg1: JsValue| {
        let params = if let Some(fmt) = arg0.as_string() {
            let mut map = match js_to_json(&arg1) {
                Value::Object(m) => m,
                _ => serde_json::Map::new(),
            };
            map.insert("format".to_owned(), Value::String(fmt));
            Value::Object(map)
        } else {
            js_to_json(&arg0)
        };
        enqueue_promise(&exp_state, "io.export".to_owned(), params)
    });
    let _ = Reflect::set(&obj, &JsValue::from_str("export"), exp_cb.as_ref());
    exp_cb.forget();
    obj
}

fn parse_io_import_args(arg0: &JsValue, arg1: &JsValue) -> Value {
    if let Some(filename) = arg0.as_string() {
        return bytes_to_import_params(filename, arg1);
    }
    let name = Reflect::get(arg0, &JsValue::from_str("name")).ok().and_then(|v| v.as_string()).unwrap_or_else(|| "import.bin".to_owned());
    if let Ok(bytes_val) = Reflect::get(arg0, &JsValue::from_str("bytes"))
        && !bytes_val.is_undefined()
        && !bytes_val.is_null()
    {
        return bytes_to_import_params(name, &bytes_val);
    }
    js_to_json(arg0)
}

fn bytes_to_import_params(name: String, data: &JsValue) -> Value {
    if let Ok(arr) = data.clone().dyn_into::<Uint8Array>() {
        json!({ "name": name, "bytes_base64": STANDARD.encode(arr.to_vec()) })
    } else if let Ok(buf) = data.clone().dyn_into::<js_sys::ArrayBuffer>() {
        let arr = Uint8Array::new(&buf);
        json!({ "name": name, "bytes_base64": STANDARD.encode(arr.to_vec()) })
    } else if let Some(s) = data.as_string() {
        json!({ "name": name, "data": s })
    } else {
        json!({ "name": name, "data": js_to_json(data) })
    }
}

fn bind_theme_arg(host: &Object, name: &str, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut(JsValue) -> Promise>::new(move |val: JsValue| {
        let params = if let Some(dark) = val.as_bool() {
            json!({ "dark": dark, "mode": if dark { "dark" } else { "light" } })
        } else if let Some(mode) = val.as_string() {
            json!({ "mode": mode })
        } else {
            // `{mode?, dark?, preset?, embedded?}`
            js_to_json(&val)
        };
        enqueue_promise(&state, "ui.theme".to_owned(), params)
    });
    let _ = Reflect::set(host, &JsValue::from_str(name), cb.as_ref());
    cb.forget();
}

/// `host.setView("mix", {mixSeparate})` or `host.setView({mode, mixSeparate})`.
fn bind_view(host: &Object, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut(JsValue, JsValue) -> Promise>::new(move |mode: JsValue, opts: JsValue| {
        let params = match mode.as_string() {
            Some(m) => {
                let mut map = match js_to_json(&opts) {
                    Value::Object(m) => m,
                    _ => serde_json::Map::new(),
                };
                map.insert("mode".to_owned(), Value::String(m));
                Value::Object(map)
            }
            None => js_to_json(&mode),
        };
        enqueue_promise(&state, "view.set".to_owned(), params)
    });
    let _ = Reflect::set(host, &JsValue::from_str("setView"), cb.as_ref());
    cb.forget();
}

/// `host.<name>(true|false)` or `host.<name>({field: …})`.
fn bind_flag(host: &Object, name: &str, method: &'static str, field: &'static str, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut(JsValue) -> Promise>::new(move |val: JsValue| {
        let params = match val.as_bool() {
            Some(b) => json!({ field: b }),
            None => js_to_json(&val),
        };
        enqueue_promise(&state, method.to_owned(), params)
    });
    let _ = Reflect::set(host, &JsValue::from_str(name), cb.as_ref());
    cb.forget();
}

/// `host.<name>(object)`, or a JSON string / number placed under `field`.
fn bind_object_method(host: &Object, name: &str, method: &'static str, field: &'static str, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut(JsValue) -> Promise>::new(move |val: JsValue| {
        let params = if let Some(text) = val.as_string() {
            json!({ field: text })
        } else if let Some(n) = val.as_f64() {
            json!({ field: n })
        } else {
            js_to_json(&val)
        };
        enqueue_promise(&state, method.to_owned(), params)
    });
    let _ = Reflect::set(host, &JsValue::from_str(name), cb.as_ref());
    cb.forget();
}

/// `host.importSourceBytes(sourceKey, bytes, name?)`.
fn bind_import_source(host: &Object, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut(JsValue, JsValue, JsValue) -> Promise>::new(move |key: JsValue, data: JsValue, name: JsValue| {
        let params = match key.as_string() {
            Some(k) => {
                let display = name.as_string().unwrap_or_else(|| k.clone());
                let mut p = bytes_to_import_params(display, &data);
                if let Value::Object(map) = &mut p {
                    map.insert("sourceKey".to_owned(), Value::String(k));
                }
                p
            }
            None => parse_io_import_args(&key, &data),
        };
        enqueue_promise(&state, "audio.import_source_bytes".to_owned(), params)
    });
    let _ = Reflect::set(host, &JsValue::from_str("importSourceBytes"), cb.as_ref());
    cb.forget();
}

fn bind_request(host: &Object, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut(JsValue, JsValue) -> Promise>::new(move |method: JsValue, params: JsValue| {
        let m = method.as_string().unwrap_or_default();
        let p = js_to_json(&params);
        enqueue_promise(&state, m, p)
    });
    let _ = Reflect::set(host, &JsValue::from_str("request"), cb.as_ref());
    cb.forget();
}

fn bind_execute(host: &Object, name: &str, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut(JsValue, JsValue) -> Promise>::new(move |cmd: JsValue, params: JsValue| {
        let id = cmd.as_string().unwrap_or_default();
        let arg = js_to_json(&params);
        enqueue_promise(&state, "engine.execute".to_owned(), json!({ "command": id, "params": arg }))
    });
    let _ = Reflect::set(host, &JsValue::from_str(name), cb.as_ref());
    cb.forget();
}

fn bind_filter_method(host: &Object, name: &str, method: &'static str, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut(JsValue) -> Promise>::new(move |filter: JsValue| {
        let p = match filter.as_string() {
            Some(f) if !f.is_empty() => json!({ "filter": f }),
            _ => json!({}),
        };
        enqueue_promise(&state, method.to_owned(), p)
    });
    let _ = Reflect::set(host, &JsValue::from_str(name), cb.as_ref());
    cb.forget();
}

fn bind_detail_method(host: &Object, name: &str, method: &'static str, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut(JsValue) -> Promise>::new(move |detail: JsValue| {
        let p = match detail.as_string() {
            Some(d) if !d.is_empty() => json!({ "detail": d }),
            _ => json!({}),
        };
        enqueue_promise(&state, method.to_owned(), p)
    });
    let _ = Reflect::set(host, &JsValue::from_str(name), cb.as_ref());
    cb.forget();
}

fn bind_single_arg(host: &Object, name: &str, method: &'static str, field: &'static str, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut(JsValue) -> Promise>::new(move |val: JsValue| {
        enqueue_promise(&state, method.to_owned(), json!({ field: js_to_json(&val) }))
    });
    let _ = Reflect::set(host, &JsValue::from_str(name), cb.as_ref());
    cb.forget();
}

fn bind_no_arg(host: &Object, name: &str, method: &'static str, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut() -> Promise>::new(move || enqueue_promise(&state, method.to_owned(), json!({})));
    let _ = Reflect::set(host, &JsValue::from_str(name), cb.as_ref());
    cb.forget();
}

fn bind_open(host: &Object, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut(JsValue, JsValue) -> Promise>::new(move |name: JsValue, data: JsValue| {
        let filename = name.as_string().unwrap_or_else(|| "import.bin".to_owned());
        let params = if let Ok(arr) = data.clone().dyn_into::<Uint8Array>() {
            let bytes = arr.to_vec();
            json!({ "name": filename, "bytes_base64": STANDARD.encode(&bytes) })
        } else if let Some(s) = data.as_string() {
            json!({ "name": filename, "data": s })
        } else {
            json!({ "name": filename, "data": js_to_json(&data) })
        };
        enqueue_promise(&state, "io.import".to_owned(), params)
    });
    let _ = Reflect::set(host, &JsValue::from_str("open"), cb.as_ref());
    cb.forget();
}

fn bind_handoff(host: &Object, inner: &Rc<RefCell<BridgeInner>>) {
    let state = inner.clone();
    let cb = Closure::<dyn FnMut(JsValue, JsValue) -> Promise>::new(move |target: JsValue, payload: JsValue| {
        let tgt = target.as_string().unwrap_or_default();
        enqueue_promise(&state, "doc.handoff".to_owned(), json!({ "target": tgt, "payload": js_to_json(&payload) }))
    });
    let _ = Reflect::set(host, &JsValue::from_str("emitHandoff"), cb.as_ref());
    cb.forget();
}

fn enqueue_promise(state: &Rc<RefCell<BridgeInner>>, method: String, params: Value) -> Promise {
    Promise::new(&mut |resolve, reject| {
        let mut st = state.borrow_mut();
        st.queue.push(PendingCall { method: method.clone(), params: params.clone(), resolve, reject });
        if let Some(ctx) = &st.ctx {
            ctx.request_repaint();
        }
    })
}

pub(crate) fn js_to_json(val: &JsValue) -> Value {
    if val.is_undefined() || val.is_null() {
        return json!({});
    }
    let Ok(str_val) = JSON::stringify(val) else {
        return json!({});
    };
    str_val.as_string().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!({}))
}

pub(crate) fn json_to_js(val: &Value) -> JsValue {
    let Ok(s) = serde_json::to_string(val) else {
        return JsValue::NULL;
    };
    JSON::parse(&s).unwrap_or(JsValue::NULL)
}

pub(crate) fn value_to_mount_js(val: &Value) -> JsValue {
    let js_val = json_to_js(val);
    if let (Some(b64), Some(_)) = (val.get("bytes_base64").and_then(Value::as_str), val.get("format").and_then(Value::as_str))
        && let Ok(decoded) = STANDARD.decode(b64)
    {
        let arr = Uint8Array::from(decoded.as_slice());
        let _ = Reflect::set(&js_val, &JsValue::from_str("bytes"), &arr);
        let _ = Reflect::set(&js_val, &JsValue::from_str("data"), &arr);
    }
    js_val
}

fn resolve_value(resolve: &Function, val: &Value) {
    let js_val = value_to_mount_js(val);
    let _ = resolve.call1(&JsValue::NULL, &js_val);
}

fn reject_str(reject: &Function, msg: &str) {
    let _ = reject.call1(&JsValue::NULL, &js_sys::Error::new(msg).into());
}

fn resolve_result(resolve: &Function, reject: &Function, res: Result<Value, String>) {
    match res {
        Ok(val) => resolve_value(resolve, &val),
        Err(msg) => reject_str(reject, &msg),
    }
}

fn resolve_control_reply(resolve: &Function, reject: &Function, reply: &Value) {
    if reply.get("ok").and_then(Value::as_bool) == Some(true) {
        let payload = reply.get("result").cloned().unwrap_or(Value::Null);
        resolve_value(resolve, &payload);
    } else {
        let msg = reply.get("error").and_then(Value::as_str).unwrap_or("control request failed");
        reject_str(reject, msg);
    }
}

pub fn emit_event(suffix: &str, detail: &Value) {
    let Some(window) = web_sys::window() else { return };
    let name = format!("{ENGINE_NAME}:{suffix}");
    let init = CustomEventInit::new();
    init.set_detail(&json_to_js(detail));
    if let Ok(event) = CustomEvent::new_with_event_init_dict(&name, &init) {
        let _ = window.dispatch_event(&event);
    }
    if let Some(doc) = window.document()
        && let Ok(event) = CustomEvent::new_with_event_init_dict(&name, &init)
    {
        let _ = doc.dispatch_event(&event);
    }
}

/// Dispatches `name` (no engine prefix) on the window, for listeners that use Song Studio's names.
///
/// It is dispatched on the studio's `<canvas>` and bubbles, so listeners on the canvas, the
/// document and the window each hear it once; without the canvas it goes to the window.
fn emit_raw_event(name: &str, detail: &Value) {
    emit_raw_js_event(name, &json_to_js(detail));
}

fn emit_raw_js_event(name: &str, detail: &JsValue) {
    let Some(window) = web_sys::window() else { return };
    let init = CustomEventInit::new();
    init.set_detail(detail);
    init.set_bubbles(true);
    let Ok(event) = CustomEvent::new_with_event_init_dict(name, &init) else { return };
    let canvas_el = window.document().and_then(|d| {
        d.get_element_by_id(CANVAS_ID)
            .or_else(|| d.query_selector("canvas[data-host=\"page\"][data-engine=\"fogbreak-sound-ui\"]").ok().flatten())
    });
    match canvas_el {
        Some(canvas) => {
            let _ = canvas.dispatch_event(&event);
        }
        None => {
            let _ = window.dispatch_event(&event);
        }
    }
}

fn trigger_browser_download(name: &str, bytes: &[u8]) -> Result<(), String> {
    let js = |e: JsValue| format!("Download failed: {e:?}");
    let window = web_sys::window().ok_or("no window")?;
    let document = window.document().ok_or("no document")?;
    let parts = Array::of1(&Uint8Array::from(bytes));
    let opts = BlobPropertyBag::new();
    let ext = name.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase());
    opts.set_type(match ext.as_deref() {
        Some("scraftz") => "application/zip",
        Some("mid" | "midi") => "audio/midi",
        Some("svg") => "image/svg+xml",
        Some("txt") => "text/plain",
        Some("json" | "scraft") => "application/json",
        Some("musicxml") => "application/vnd.recordare.musicxml+xml",
        ext => ext.and_then(craft_audio::encode_format_for).map_or("application/octet-stream", craft_audio::EncodeFormat::mime_type),
    });
    let blob = Blob::new_with_u8_array_sequence_and_options(&parts, &opts).map_err(js)?;
    let url = Url::create_object_url_with_blob(&blob).map_err(js)?;
    let a: HtmlAnchorElement = document.create_element("a").map_err(js)?.dyn_into().map_err(|_| "not an anchor".to_owned())?;
    a.set_href(&url);
    a.set_download(name);
    a.style().set_property("display", "none").map_err(js)?;
    document.body().ok_or("no body")?.append_child(&a).map_err(js)?;
    a.click();
    a.remove();
    let revoke = Closure::once_into_js(move || {
        let _ = Url::revoke_object_url(&url);
    });
    window.set_timeout_with_callback_and_timeout_and_arguments_0(revoke.unchecked_ref(), 10_000).map_err(js)?;
    Ok(())
}
