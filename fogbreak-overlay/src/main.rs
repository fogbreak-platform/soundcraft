#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod project_bridge;
mod slice_contract;

#[cfg(target_arch = "wasm32")]
mod fonts;
#[cfg(target_arch = "wasm32")]
mod host_bridge;
#[cfg(target_arch = "wasm32")]
mod mount;
#[cfg(target_arch = "wasm32")]
mod slice_views;
#[cfg(target_arch = "wasm32")]
mod theme;

#[cfg(target_arch = "wasm32")]
pub use mount::mount_canvas;

#[cfg(target_arch = "wasm32")]
mod web_app {
    use crate::host_bridge::deliver_file;
    use crate::mount::mount_canvas;
    use soundcraft_engine::io;
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::JsValue;

    const LOADING_ID: &str = "fogbreak_loading";

    fn query() -> String {
        web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default()
    }

    pub fn start() {
        eframe::WebLogger::init(log::LevelFilter::Info).ok();
        io::set_deliver(deliver_file);

        let Some(document) = web_sys::window().and_then(|w| w.document()) else {
            return;
        };
        let auto_canvas = document
            .query_selector("canvas[data-auto-mount=\"true\"]")
            .ok()
            .flatten()
            .and_then(|el| el.dyn_into::<web_sys::HtmlCanvasElement>().ok());
        let Some(canvas) = auto_canvas else {
            return;
        };

        wasm_bindgen_futures::spawn_local(async move {
            let q = query();
            let opts_json = serde_json::json!({
                "engineId": crate::slice_contract::ENGINE_ID,
                "panelSlice": "full",
                "embeddedChrome": q.contains("embedded"),
                "empty": q.contains("empty"),
                "preferredBackend": if q.contains("webgl") { "webgl2" } else { "auto" },
                "wgpuSetup": "existing",
            });
            let opts = crate::host_bridge::json_to_js(&opts_json);
            let promise = mount_canvas(canvas, opts);
            let res = wasm_bindgen_futures::JsFuture::from(promise).await;
            if let Some(el) = document.get_element_by_id(LOADING_ID) {
                match res {
                    Ok(_) => el.remove(),
                    Err(err) => {
                        el.set_text_content(Some(&format!(
                            "Fogbreak Sound failed to start: {:?}. A browser with WebGPU or WebGL2 is required.",
                            JsValue::from(err)
                        )));
                    }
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
