//! WebKitGTK delegates media permission decisions to the embedding application.
use std::{cell::Cell, rc::Rc};

use tauri::{Manager, Webview};
use webkit2gtk::{
    glib::{self, prelude::*, translate::ToGlibPtr},
    LoadEvent, PermissionRequestExt, SettingsExt, UserMediaPermissionRequest,
    UserMediaPermissionRequestExt, WebViewExt,
};

use crate::profiles::{confirm_microphone, BrowserNavigationState};

fn microphone_only(audio: bool, video: bool, display: bool) -> bool {
    audio && !video && !display
}

pub fn install(webview: Webview) {
    if webview.label() != "main" && !webview.label().starts_with("workspace-") {
        return;
    }
    let app = webview.app_handle().clone();
    let label = webview.label().to_owned();
    if let Err(error) = webview.with_webview(move |platform| {
        let view = platform.inner();
        if let Some(settings) = WebViewExt::settings(&view) {
            settings.set_enable_media_stream(true);
        }
        let document = Rc::new(Cell::new(0u64));
        let generation = document.clone();
        view.connect_load_changed(move |_, event| {
            if event == LoadEvent::Started {
                generation.set(generation.get().wrapping_add(1));
            }
        });
        let pending = Rc::new(Cell::new(false));
        view.connect_permission_request(move |view, request| {
            let Some(media) = request.downcast_ref::<UserMediaPermissionRequest>() else {
                return false;
            };
            // The display-capture getter exists since WebKitGTK 2.34; the Rust
            // bindings expose it only through ffi. The borrowed request is live here.
            let display = unsafe {
                webkit2gtk::ffi::webkit_user_media_permission_is_for_display_device(
                    media.to_glib_none().0,
                ) != 0
            };
            let uri = view.uri().and_then(|uri| reqwest::Url::parse(&uri).ok());
            let window = app.get_webview_window(&label);
            let Some((url, window)) = uri.zip(window).filter(|(url, _)| {
                matches!(url.scheme(), "http" | "https")
                    && app.state::<BrowserNavigationState>().allows(url)
            }) else {
                request.deny();
                return true;
            };
            if !microphone_only(
                media.is_for_audio_device(),
                media.is_for_video_device(),
                display,
            ) || pending.replace(true)
            {
                request.deny();
                return true;
            }

            let app = app.clone();
            let request = request.clone();
            let pending = pending.clone();
            let document = document.clone();
            let requested_document = document.get();
            glib::MainContext::default().spawn_local(async move {
                let allowed =
                    tauri::async_runtime::spawn(confirm_microphone(window, url.clone())).await;
                pending.set(false);
                if matches!(allowed, Ok(Ok(true)))
                    && document.get() == requested_document
                    && app.state::<BrowserNavigationState>().allows(&url)
                {
                    request.allow();
                } else {
                    request.deny();
                }
            });
            true
        });
    }) {
        tracing::warn!(%error, "could not install the WebKitGTK microphone handler");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_audio_capture_is_eligible_for_consent() {
        assert!(microphone_only(true, false, false));
        for (audio, video, display) in [
            (false, false, false),
            (true, true, false),
            (false, true, false),
            (true, false, true),
            (false, false, true),
            (true, true, true),
        ] {
            assert!(!microphone_only(audio, video, display));
        }
    }
}
