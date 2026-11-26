use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

const SHADE_LABEL: &str = "shade";

fn reveal(window: &tauri::WebviewWindow) {
    let _ = window.show();
    let _ = window.set_always_on_top(true);
    let _ = window.set_fullscreen(true);
    let _ = window.set_focus();
}

/// Cover this computer's screen with black. Running programs keep going.
#[tauri::command]
pub fn show_screen_shade(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(SHADE_LABEL) {
        reveal(&window);
        return Ok(());
    }

    let window = WebviewWindowBuilder::new(&app, SHADE_LABEL, WebviewUrl::App("shade.html".into()))
        .title("Daylight")
        .decorations(false)
        .always_on_top(true)
        .fullscreen(true)
        .skip_taskbar(true)
        .resizable(false)
        .focused(true)
        .visible(true)
        .background_color(tauri::window::Color(0, 0, 0, 255))
        .build()
        .map_err(|error| error.to_string())?;

    reveal(&window);
    Ok(())
}

#[tauri::command]
pub fn hide_screen_shade(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(SHADE_LABEL) {
        let _ = window.hide();
    }
    Ok(())
}
