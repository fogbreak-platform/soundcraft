#![cfg(target_arch = "wasm32")]

use crate::theme;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use js_sys::{Array, Function, JSON, Object, Promise, Reflect, Uint8Array};
use serde_json::{Value, json};
use soundcraft_engine::io::{
    BUNDLE_EXTENSION, Bounce, export_midi, import_audio_bytes, import_midi_bytes, session_bundle, write_file,
};
use soundcraft_ui_egui::{ControlRequest, SoundApp};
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

#[derive(Default)]
struct BridgeInner {
    ctx: Option<egui::Context>,
    queue: Vec<PendingCall>,
    native: Vec<PendingNative>,
    control_tx: Option<Sender<ControlRequest>>,
    ready_sent: bool,
    last_dirty: Option<bool>,
    last_rev: u64,
}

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

impl HostBridge {
    pub fn install(ctx: &egui::Context, control_tx: Sender<ControlRequest>) -> Self {
        let inner = Rc::new(RefCell::new(BridgeInner {
            ctx: Some(ctx.clone()),
            control_tx: Some(control_tx),
            ..BridgeInner::default()
        }));
        attach_window_api(&inner);
        Self { inner }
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
        self.emit_dirty_if_changed(app);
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
        match call.method.as_str() {
            "ping" => resolve_value(
                &call.resolve,
                &json!({
                    "ok": true,
                    "engine": ENGINE_NAME,
                    "hostKey": HOST_KEY,
                    "version": env!("CARGO_PKG_VERSION"),
                }),
            ),
            "engine.commands" | "commands.list" | "listCommands" => {
                resolve_result(&call.resolve, &call.reject, list_all_commands(app, &call.params));
            }
            "commands.describe" | "command.describe" | "describeCommand" => {
                resolve_result(&call.resolve, &call.reject, describe_command(&call.params));
            }
            "ui.theme" | "theme.get" | "theme.set" => {
                resolve_result(&call.resolve, &call.reject, handle_theme(app, ctx, &call.method, &call.params));
            }
            "io.formats" => resolve_value(&call.resolve, &supported_formats()),
            "io.import" | "doc.open" | "file.open" | "open" => {
                resolve_result(&call.resolve, &call.reject, handle_import(app, &call.params));
            }
            "io.export" => {
                resolve_result(&call.resolve, &call.reject, handle_export(app, &call.params));
            }
            "doc.handoff" | "handoff.emit" => {
                let target = call.params.get("target").and_then(Value::as_str).unwrap_or("");
                let payload = call.params.get("payload").cloned().unwrap_or(Value::Null);
                emit_event("handoff", &json!({ "target": target, "payload": payload }));
                resolve_value(&call.resolve, &json!({ "emitted": true, "target": target }));
            }
            _ => self.forward_to_sound_app(ctx, call),
        }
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
        self.inner.borrow_mut().native.push(PendingNative {
            rx,
            resolve: call.resolve,
            reject: call.reject,
        });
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
        for (id, label) in [
            ("io.formats", "List Supported Import/Export Formats"),
            ("io.import", "Import Session, Audio, or MIDI Bytes"),
            ("io.export", "Export Session Bundle, Audio, MIDI, or Score"),
            ("doc.handoff", "Emit Cross-App Handoff Event"),
            ("commands.describe", "Describe Command Metadata"),
        ] {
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
    Err(format!("unknown command `{id}`"))
}

fn capabilities_json() -> Value {
    json!({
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

fn handle_theme(app: &mut SoundApp, ctx: &egui::Context, method: &str, params: &Value) -> Result<Value, String> {
    let want_get = method == "theme.get" || (params.get("mode").is_none() && params.get("dark").is_none());
    if want_get {
        let light = soundcraft_ui_egui::theme::wants_light(ctx, app.ui.theme);
        return Ok(json!({
            "mode": app.ui.theme.id(),
            "theme": if light { "light" } else { "dark" },
            "dark": !light,
        }));
    }
    let next_params = if let Some(dark) = params.get("dark").and_then(Value::as_bool) {
        json!({ "mode": if dark { "dark" } else { "light" } })
    } else {
        params.clone()
    };
    let result = app.run("ui.theme", next_params).map_err(|e| e.to_string())?;
    let light = soundcraft_ui_egui::theme::wants_light(ctx, app.ui.theme);
    soundcraft_ui_egui::theme::apply(ctx, light);
    theme::apply_palette(ctx, !light);
    let payload = json!({
        "mode": result.get("mode").and_then(Value::as_str).unwrap_or(app.ui.theme.id()),
        "theme": if light { "light" } else { "dark" },
        "dark": !light,
    });
    emit_event("theme", &payload);
    Ok(payload)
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
    let name = params
        .get("name")
        .or_else(|| params.get("filename"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("import.bin");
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
    let (_, bytes) = run_with_captured_delivery(download, || {
        app.engine.execute(cmd, &json!({ "path": &name })).map(|_| ()).map_err(|e| e.to_string())
    })?;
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
    CAPTURED_FILE
        .with(|slot| slot.borrow_mut().take())
        .ok_or_else(|| "export completed without output bytes".to_owned())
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
    let name = Reflect::get(arg0, &JsValue::from_str("name"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_else(|| "import.bin".to_owned());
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
        } else {
            json!({ "mode": js_to_json(&val) })
        };
        enqueue_promise(&state, "ui.theme".to_owned(), params)
    });
    let _ = Reflect::set(host, &JsValue::from_str(name), cb.as_ref());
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

fn js_to_json(val: &JsValue) -> Value {
    if val.is_undefined() || val.is_null() {
        return json!({});
    }
    let Ok(str_val) = JSON::stringify(val) else {
        return json!({});
    };
    str_val
        .as_string()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}))
}

fn json_to_js(val: &Value) -> JsValue {
    let Ok(s) = serde_json::to_string(val) else {
        return JsValue::NULL;
    };
    JSON::parse(&s).unwrap_or(JsValue::NULL)
}

fn resolve_value(resolve: &Function, val: &Value) {
    let js_val = json_to_js(val);
    if let (Some(b64), Some(_)) = (
        val.get("bytes_base64").and_then(Value::as_str),
        val.get("format").and_then(Value::as_str),
    ) && let Ok(decoded) = STANDARD.decode(b64)
    {
        let arr = Uint8Array::from(decoded.as_slice());
        let _ = Reflect::set(&js_val, &JsValue::from_str("bytes"), &arr);
        let _ = Reflect::set(&js_val, &JsValue::from_str("data"), &arr);
    }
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
        let msg = reply
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("control request failed");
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
        ext => ext
            .and_then(craft_audio::encode_format_for)
            .map_or("application/octet-stream", craft_audio::EncodeFormat::mime_type),
    });
    let blob = Blob::new_with_u8_array_sequence_and_options(&parts, &opts).map_err(js)?;
    let url = Url::create_object_url_with_blob(&blob).map_err(js)?;
    let a: HtmlAnchorElement = document
        .create_element("a")
        .map_err(js)?
        .dyn_into()
        .map_err(|_| "not an anchor".to_owned())?;
    a.set_href(&url);
    a.set_download(name);
    a.style().set_property("display", "none").map_err(js)?;
    document.body().ok_or("no body")?.append_child(&a).map_err(js)?;
    a.click();
    a.remove();
    let revoke = Closure::once_into_js(move || {
        let _ = Url::revoke_object_url(&url);
    });
    window
        .set_timeout_with_callback_and_timeout_and_arguments_0(revoke.unchecked_ref(), 10_000)
        .map_err(js)?;
    Ok(())
}
