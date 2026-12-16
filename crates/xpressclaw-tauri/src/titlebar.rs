//! Linux GTK3 Client-Side Decoration (CSD) titlebar management.
//!
//! Turning off GTK decorations with `set_decorations(false)` strips both the
//! titlebar and GTK's CSD frame, leaving floating windows without a drop shadow
//! or native edge-resize handles. Instead, we install a collapsible titlebar
//! container before the window is realized so GTK keeps CSD active (drawing the
//! theme shadow when floating and automatically removing it when maximized,
//! tiled, or fullscreen) while letting the frontend hide the native `HeaderBar`
//! child once its custom titlebar mounts.

use std::sync::Once;

use gtk::prelude::*;
use tracing::warn;

const TITLEBAR_CONTAINER_CLASS: &str = "xpressclaw-titlebar";
const COLLAPSED_TITLEBAR_CLASS: &str = "xpressclaw-collapsed-titlebar";

const COLLAPSED_TITLEBAR_CSS: &str = "
window.csd .xpressclaw-collapsed-titlebar,
window.csd .xpressclaw-collapsed-titlebar.titlebar,
.xpressclaw-collapsed-titlebar,
.xpressclaw-collapsed-titlebar.titlebar {
    min-height: 0;
    min-width: 0;
    margin: 0;
    padding: 0;
    border: 0;
    border-width: 0;
    border-radius: 0;
    box-shadow: none;
    background: transparent;
    background-image: none;
}
";

static CSS_REGISTERED: Once = Once::new();

fn decoration_layout(resizable: bool) -> &'static str {
    if resizable {
        "menu:minimize,maximize,close"
    } else {
        "menu:minimize,close"
    }
}

fn ensure_collapsed_titlebar_css(window: &gtk::ApplicationWindow, container: &gtk::Box) {
    if let Some(screen) = GtkWindowExt::screen(window) {
        CSS_REGISTERED.call_once(|| {
            let provider = gtk::CssProvider::new();
            if let Err(error) = provider.load_from_data(COLLAPSED_TITLEBAR_CSS.as_bytes()) {
                warn!(%error, "could not load collapsed titlebar CSS");
                return;
            }
            gtk::StyleContext::add_provider_for_screen(
                &screen,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        });
    } else {
        let provider = gtk::CssProvider::new();
        if let Err(error) = provider.load_from_data(COLLAPSED_TITLEBAR_CSS.as_bytes()) {
            warn!(%error, "could not load fallback collapsed titlebar CSS");
            return;
        }
        container
            .style_context()
            .add_provider(&provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }
}

fn managed_titlebar(window: &gtk::ApplicationWindow) -> Option<(gtk::Box, gtk::HeaderBar)> {
    let container = window.titlebar()?.downcast::<gtk::Box>().ok()?;
    if !container
        .style_context()
        .has_class(TITLEBAR_CONTAINER_CLASS)
    {
        return None;
    }
    let header = container
        .children()
        .into_iter()
        .find_map(|child| child.downcast::<gtk::HeaderBar>().ok())?;
    Some((container, header))
}

fn install_on_gtk_window(window: &gtk::ApplicationWindow) -> Result<(), String> {
    if managed_titlebar(window).is_some() {
        return Ok(());
    }
    if window.is_realized() {
        return Err("cannot install GTK CSD titlebar after window is realized".to_string());
    }

    // Ensure an RGBA visual on composited X11 displays so GTK's CSD shadow can
    // render with alpha transparency. Wayland always provides an RGBA visual.
    if let Some(screen) = GtkWindowExt::screen(window) {
        if screen.is_composited() {
            if let Some(visual) = screen.rgba_visual() {
                window.set_visual(Some(&visual));
            }
        }
    }

    let header = gtk::HeaderBar::builder()
        .show_close_button(true)
        .decoration_layout(decoration_layout(window.is_resizable()))
        .build();
    window
        .bind_property("title", &header, "title")
        .sync_create()
        .build();

    let header_weak = header.downgrade();
    window.connect_resizable_notify(move |win| {
        if let Some(header) = header_weak.upgrade() {
            header.set_decoration_layout(Some(decoration_layout(win.is_resizable())));
        }
    });

    // Tauri/tao calls `window.show_all()` whenever a hidden window is shown
    // (on startup and tray restore). Opt the HeaderBar out of `show_all()` so
    // it stays hidden while the custom frontend titlebar is active.
    let start_collapsed = !window.is_decorated();
    header.set_no_show_all(true);
    if start_collapsed {
        header.hide();
    } else {
        header.show();
    }

    let container = gtk::Box::new(gtk::Orientation::Vertical, 0);
    container
        .style_context()
        .add_class(TITLEBAR_CONTAINER_CLASS);
    if start_collapsed {
        container
            .style_context()
            .add_class(COLLAPSED_TITLEBAR_CLASS);
    }
    ensure_collapsed_titlebar_css(window, &container);
    container.pack_start(&header, false, false, 0);
    container.show();

    window.set_titlebar(Some(&container));
    window.set_decorated(true);
    Ok(())
}

fn apply_custom_titlebar(window: &gtk::ApplicationWindow, custom: bool) {
    if let Some((container, header)) = managed_titlebar(window) {
        window.set_decorated(true);
        if custom {
            header.hide();
            container
                .style_context()
                .add_class(COLLAPSED_TITLEBAR_CLASS);
        } else {
            container
                .style_context()
                .remove_class(COLLAPSED_TITLEBAR_CLASS);
            header.show();
        }
        return;
    }

    // Fallback for windows created outside our pre-realize hook (for example
    // legacy frontend plugin window creation).
    window.set_decorated(!custom);
}

/// Install the collapsible GTK3 CSD titlebar on a window that has not been
/// shown yet. Must be called from the GTK main thread (such as Tauri's `setup`).
pub fn install(window: &tauri::WebviewWindow) -> Result<(), String> {
    let gtk_window = window.gtk_window().map_err(|error| error.to_string())?;
    install_on_gtk_window(&gtk_window)
}

/// Install the collapsible GTK3 CSD titlebar from an async command running off
/// the GTK main thread.
pub async fn install_async(window: &tauri::WebviewWindow) -> Result<(), String> {
    run_on_main_window(window, install_on_gtk_window).await
}

/// Collapse the native GTK `HeaderBar` while keeping GTK CSD decorations (and
/// their floating drop shadow) enabled.
pub async fn enable_custom(window: &tauri::WebviewWindow) -> Result<(), String> {
    run_on_main_window(window, |gtk_window| {
        apply_custom_titlebar(gtk_window, true);
        Ok(())
    })
    .await
}

/// Restore the native GTK `HeaderBar` when navigating to a page that may not
/// render the custom titlebar (older remote servers or network error pages).
pub fn restore_native(window: &tauri::Window) {
    if gtk::is_initialized_main_thread() {
        match window.gtk_window() {
            Ok(gtk_window) => apply_custom_titlebar(&gtk_window, false),
            Err(error) => warn!(%error, "could not access GTK window to restore native titlebar"),
        }
        return;
    }

    let window_for_thread = window.clone();
    if let Err(error) = window.run_on_main_thread(move || match window_for_thread.gtk_window() {
        Ok(gtk_window) => apply_custom_titlebar(&gtk_window, false),
        Err(error) => warn!(%error, "could not access GTK window to restore native titlebar"),
    }) {
        warn!(%error, "could not schedule native titlebar restoration on main thread");
    }
}

async fn run_on_main_window<F>(window: &tauri::WebviewWindow, operation: F) -> Result<(), String>
where
    F: FnOnce(&gtk::ApplicationWindow) -> Result<(), String> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let window_for_thread = window.clone();
    window
        .run_on_main_thread(move || {
            let outcome = window_for_thread
                .gtk_window()
                .map_err(|error| error.to_string())
                .and_then(|gtk_window| operation(&gtk_window));
            let _ = tx.send(outcome);
        })
        .map_err(|error| error.to_string())?;
    rx.await
        .map_err(|_| "main thread dropped titlebar operation".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoration_layout_matches_resizable_state() {
        assert_eq!(decoration_layout(true), "menu:minimize,maximize,close");
        assert_eq!(decoration_layout(false), "menu:minimize,close");
    }

    #[test]
    fn collapsed_titlebar_css_targets_csd_titlebar_class() {
        assert!(COLLAPSED_TITLEBAR_CSS.contains(COLLAPSED_TITLEBAR_CLASS));
        assert!(COLLAPSED_TITLEBAR_CSS.contains("min-height: 0"));
        assert!(COLLAPSED_TITLEBAR_CSS.contains("border-width: 0"));
    }
}
