use std::path::Path;

use reqwest::{header, Url};
use tauri_plugin_dialog::DialogExt;
use tokio::io::AsyncWriteExt;
use xpressclaw_core::desktop_auth::BROWSER_SESSION_COOKIE;

use crate::profiles::{download_session_cookie, http_client_builder, ProfileState};

/// Stream the selected instance's response to the file chosen in the native Save dialog.
#[tauri::command]
pub async fn save_instance_download(
    webview: tauri::WebviewWindow,
    state: tauri::State<'_, ProfileState>,
    url: String,
    filename: String,
) -> Result<(), String> {
    let url = Url::parse(&url).map_err(|error| error.to_string())?;
    let session = download_session_cookie(&state, &webview, &url).await?;
    let client = http_client_builder()
        .read_timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|error| error.to_string())?;
    let mut request = client.get(url);
    if let Some(session) = session {
        request = request.header(
            header::COOKIE,
            format!("{BROWSER_SESSION_COOKIE}={}", session.value()),
        );
    }
    let mut response = request
        .send()
        .await
        .map_err(|error| error.without_url().to_string())?;
    if !response.status().is_success() {
        return Err(format!("The instance returned HTTP {}", response.status()));
    }
    let disposition = response
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let name = suggested_filename(disposition, &filename);
    let picker = webview
        .dialog()
        .file()
        .set_parent(&webview)
        .set_file_name(name);
    let Some(destination) =
        tauri::async_runtime::spawn_blocking(move || picker.blocking_save_file())
            .await
            .map_err(|error| error.to_string())?
    else {
        return Ok(());
    };
    let path = destination.into_path().map_err(|error| error.to_string())?;
    let directory = path.parent().ok_or("Choose a file in a folder")?;
    let (file, temporary) = tempfile::NamedTempFile::new_in(directory)
        .map_err(|error| error.to_string())?
        .into_parts();
    let mut file = tokio::fs::File::from_std(file);
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        file.write_all(&chunk)
            .await
            .map_err(|error| error.to_string())?;
    }
    file.flush().await.map_err(|error| error.to_string())?;
    drop(file);
    temporary.persist(path).map_err(|error| error.to_string())
}

fn suggested_filename(disposition: &str, hint: &str) -> String {
    let parameters = || disposition.split(';').skip(1).map(str::trim);
    let utf8 = parameters()
        .find_map(|param| param.strip_prefix("filename*=UTF-8''"))
        .and_then(|encoded| {
            percent_encoding::percent_decode_str(encoded)
                .decode_utf8()
                .ok()
        });
    let fallback = parameters()
        .find_map(|param| param.strip_prefix("filename="))
        .map(|value| value.trim_matches('"'));
    let name = utf8
        .as_deref()
        .or_else(|| (!hint.is_empty()).then_some(hint))
        .or(fallback)
        .unwrap_or("download");
    let basename = name.rsplit(['/', '\\']).next().unwrap_or("");
    if basename.is_empty() || Path::new(basename).file_name().is_none() {
        return "download".into();
    }
    basename
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_dialog_suggests_a_basename_and_preserves_archive_extensions() {
        assert_eq!(
            suggested_filename(
                "attachment; filename=\"old.txt\"; filename*=UTF-8''%E8%B3%87%E6%96%99.tar.gz",
                ""
            ),
            "資料.tar.gz"
        );
        assert_eq!(
            suggested_filename("attachment; filename=\"project.tar.gz\"", ""),
            "project.tar.gz"
        );
        assert_eq!(suggested_filename("", "../some\\report.txt"), "report.txt");
        assert_eq!(suggested_filename("", ".."), "download");
    }
}
