#![forbid(unsafe_code)]

pub mod app_ui;
pub mod backend;
pub mod vm_model;

#[cfg(not(target_arch = "wasm32"))]
pub mod agent_hub;
#[cfg(not(target_arch = "wasm32"))]
pub mod api_server;
#[cfg(not(target_arch = "wasm32"))]
pub mod docker_pipe;
#[cfg(not(target_arch = "wasm32"))]
pub mod linux_dav;
#[cfg(not(target_arch = "wasm32"))]
pub mod p9_server;
#[cfg(not(target_arch = "wasm32"))]
pub mod vm_runner;

#[cfg(target_arch = "wasm32")]
async fn fetch_bytes(url: &str) -> Option<Vec<u8>> {
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::JsFuture;

    let window = web_sys::window()?;
    let resp_val = JsFuture::from(window.fetch_with_str(url)).await.ok()?;
    let resp: web_sys::Response = resp_val.dyn_into().ok()?;
    if !resp.ok() {
        return None;
    }
    let ab = JsFuture::from(resp.array_buffer().ok()?).await.ok()?;
    Some(js_sys::Uint8Array::new(&ab).to_vec())
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start_web_app() {
    gpui_kit::web::init_logging();
    wasm_bindgen_futures::spawn_local(async {
        use app_ui::WorkstationApp;
        use backend::WebBackend;
        use gpui_kit::*;
        use std::borrow::Cow;
        use std::sync::Arc;

        let mut fonts: Vec<Cow<'static, [u8]>> = Vec::new();
        if let Some(b) = fetch_bytes("/font.ttf").await {
            fonts.push(Cow::Owned(b));
        }
        if let Some(b) = fetch_bytes("/font_cjk.ttf").await {
            fonts.push(Cow::Owned(b));
        }

        let backend: Arc<dyn backend::VmBackend> = Arc::new(WebBackend::new());
        gpui_kit::application()
            .with_assets(gpui_kit::assets::Assets::default())
            .run(move |cx| {
                if !fonts.is_empty() {
                    let _ = cx.text_system().add_fonts(fonts);
                }
                gpui_kit::init(cx);
                let b = Arc::clone(&backend);
                gpui_kit::open_window(WindowOptions::default(), cx, move |window, cx| {
                    cx.new(|cx| WorkstationApp::new(b, None, window, cx))
                })
                .detach_and_log_err(cx);
            });
    });
}
