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

/// Power the panel down. Programs keep running; moving the mouse wakes the screen.
#[tauri::command]
pub fn turn_off_display() -> Result<(), String> {
    #[cfg(not(windows))]
    return Err("Turning the display off is only available on Windows.".into());

    #[cfg(windows)]
    {
        // The click that pressed the button would wake the panel again if we
        // powered it down in the same instant.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(900));
            power_off_monitors();
        });
        Ok(())
    }
}

#[cfg(windows)]
fn power_off_monitors() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        SendMessageW, HWND_BROADCAST, SC_MONITORPOWER, WM_SYSCOMMAND,
    };

    unsafe {
        let _ = SendMessageW(
            HWND_BROADCAST,
            WM_SYSCOMMAND,
            Some(WPARAM(SC_MONITORPOWER as usize)),
            Some(LPARAM(2)),
        );
    }
}
