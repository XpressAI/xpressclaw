use super::{
    is_profile_http_url, require_active_profile_identity, require_active_profile_identity_for,
    require_active_profile_origin, ProfileState,
};
use tauri::{AppHandle, Manager, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};

/// Create secondary windows with exactly the same WebView settings as the main
/// window. Only the destination within the selected instance and title vary.
#[tauri::command]
pub async fn open_workspace_window(
    app: AppHandle,
    webview: tauri::WebviewWindow,
    state: State<'_, ProfileState>,
    url: String,
    title: String,
) -> Result<(), String> {
    let _guard = state.mutation_lock.lock().await;
    let (profile, _) = require_active_profile_identity(&state, &webview).await?;
    let label = format!("workspace-{}-0", uuid::Uuid::new_v4().as_u128());
    let url = workspace_window_url(&profile.url, &url, &label)?;
    let mut config = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == "main")
        .ok_or("Missing main window configuration")?
        .clone();
    config.label = label;
    config.url = tauri::WebviewUrl::External(url);
    config.title = format!("{title} — xpressclaw");
    config.visible = !cfg!(target_os = "linux");
    config.focus = true;
    let window = tauri::WebviewWindowBuilder::from_config(&app, &config)
        .and_then(|builder| builder.build())
        .map_err(|error| error.to_string())?;
    #[cfg(target_os = "linux")]
    {
        if let Err(error) = crate::titlebar::install_async(&window).await {
            tracing::warn!(%error, "could not install Linux CSD titlebar on workspace window");
        }
        window.show().map_err(|error| error.to_string())?;
        let _ = window.set_focus();
    }
    let _ = window;
    Ok(())
}

fn workspace_window_url(origin: &str, target: &str, label: &str) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse(target).map_err(|error| error.to_string())?;
    if !is_profile_http_url(origin, &url)
        || url
            .query_pairs()
            .any(|(key, _)| key == "_xpressclaw_window")
    {
        return Err("Open a workspace page on the selected instance".into());
    }
    let root = url
        .path_segments()
        .and_then(|mut parts| parts.next())
        .unwrap_or("");
    if url.path() != "/"
        && !matches!(
            root,
            "canvas"
                | "dashboard"
                | "projects"
                | "conversations"
                | "agents"
                | "tasks"
                | "automations"
                | "schedules"
                | "workflows"
                | "settings"
        )
    {
        return Err("This URL is not a workspace page".into());
    }
    url.query_pairs_mut()
        .append_pair("_xpressclaw_window", label);
    Ok(url)
}

/// Native fallback when the WebView cannot write to the clipboard in the click handler.
#[tauri::command]
pub async fn copy_text(
    webview: tauri::WebviewWindow,
    state: State<'_, ProfileState>,
    text: String,
) -> Result<(), String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    let (profile, _) = require_active_profile_identity(&state, &webview).await?;
    if !profile.local {
        let approved = confirm_device_access(
            &webview,
            "Copy to clipboard?",
            format!("Copy text from {} to your system clipboard?", profile.url),
            "Copy text",
        )
        .await?;
        if !approved {
            return Err("Copy cancelled".into());
        }
        require_active_profile_identity_for(&state, &webview, profile, false).await?;
    }
    webview
        .clipboard()
        .write_text(text)
        .map_err(|error| error.to_string())
}

/// Native image fallback for paste events whose WebView supplies no File.
/// Remote pages need explicit consent before Desktop reads the host clipboard.
#[tauri::command]
pub async fn paste_clipboard_image(
    webview: tauri::WebviewWindow,
    state: State<'_, ProfileState>,
) -> Result<tauri::ipc::Response, String> {
    use tauri_plugin_clipboard_manager::ClipboardExt;
    let (profile, _) = require_active_profile_identity(&state, &webview).await?;
    if !profile.local {
        let approved = confirm_device_access(
            &webview,
            "Paste clipboard image?",
            format!("Paste the clipboard image into {}?", profile.url),
            "Paste image",
        )
        .await?;
        if !approved {
            return Ok(tauri::ipc::Response::new(Vec::<u8>::new()));
        }
    }
    let _guard = state.mutation_lock.lock().await;
    require_active_profile_identity_for(&state, &webview, profile.clone(), false).await?;
    let handle = webview.app_handle().clone();
    let data = tauri::async_runtime::spawn_blocking(move || {
        let clipboard = handle.clipboard();
        let image = clipboard.read_image().map_err(|error| error.to_string())?;
        if image.rgba().len() > 80 * 1024 * 1024 {
            return Err("Clipboard image is too large".into());
        }
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, image.width(), image.height());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .and_then(|mut writer| writer.write_image_data(image.rgba()))
            .map_err(|error| error.to_string())?;
        if bytes.len() > 5 * 1024 * 1024 {
            return Err("Clipboard image exceeds 5 MiB".to_string());
        }
        Ok(bytes)
    })
    .await
    .map_err(|error| error.to_string())??;
    if require_active_profile_origin(&state, &webview)? != profile {
        return Err("The selected instance changed".into());
    }
    Ok(tauri::ipc::Response::new(data))
}

async fn confirm_device_access(
    webview: &tauri::WebviewWindow,
    title: &'static str,
    message: String,
    allow: &'static str,
) -> Result<bool, String> {
    let dialog = webview.clone();
    tauri::async_runtime::spawn_blocking(move || {
        dialog
            .dialog()
            .message(message)
            .parent(&dialog)
            .title(title)
            .buttons(MessageDialogButtons::OkCancelCustom(
                allow.into(),
                "Deny".into(),
            ))
            .blocking_show()
    })
    .await
    .map_err(|error| error.to_string())
}

#[cfg(target_os = "linux")]
pub(crate) async fn confirm_microphone(
    webview: tauri::WebviewWindow,
    url: reqwest::Url,
) -> Result<bool, String> {
    let state = webview.state::<ProfileState>();
    let (profile, _) = require_active_profile_identity(&state, &webview).await?;
    if !is_profile_http_url(&profile.url, &url) {
        return Ok(false);
    }
    let approved = confirm_device_access(
        &webview,
        "Allow microphone access?",
        format!(
            "Allow dictation in the XpressClaw window connected to {}?",
            profile.url
        ),
        "Allow microphone",
    )
    .await?;
    if approved {
        require_active_profile_identity_for(&state, &webview, profile, false).await?;
    }
    Ok(approved)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secondary_windows_open_only_scoped_workspace_routes() {
        let origin = "https://app.example";
        let label = "workspace-123-0";
        let url = workspace_window_url(
            origin,
            "https://app.example/agents/a?tab=files#readme",
            label,
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://app.example/agents/a?tab=files&_xpressclaw_window=workspace-123-0#readme"
        );
        for target in [
            "https://app.example:9000/tasks",
            "https://other.example/",
            "file:///tmp/test.html",
            "https://app.example/api/secret",
            "https://app.example/?_xpressclaw_window=main",
        ] {
            assert!(
                workspace_window_url(origin, target, label).is_err(),
                "{target}"
            );
        }
    }
}
