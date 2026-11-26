//! Drive the user's real Chrome/Edge window to ask Gemini.
//! Prefers DevTools selectors. If the browser is already open (profile locked),
//! falls back to focusing that window and using the mouse and keyboard.
//! Refresh pastes the prompt, sends it, and copies the reply only after Gemini stops writing.
#![allow(dead_code)]

use crate::input_macro::{click_at, clipboard_read, clipboard_write, send_hotkey};
use enigo::{Axis, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

const GEMINI_URL: &str = "https://gemini.google.com/app";
const DEBUG_PORT: u16 = 9222;
const PROMPT_MARKER: &str = "You are Daylight's morning briefing.";

#[tauri::command]
pub async fn run_gemini_browser_scout(prompt: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || scout_blocking(prompt))
        .await
        .map_err(|error| error.to_string())?
}

fn scout_blocking(prompt: String) -> Result<String, String> {
    let previous = clipboard_read().ok();
    let result = scout_inner(&prompt);
    if let Some(text) = previous {
        let _ = clipboard_write(text);
    }
    result
}

fn scout_inner(prompt: &str) -> Result<String, String> {
    if prompt.trim().is_empty() {
        return Err("Scout prompt was empty.".into());
    }

    // Open the normal logged-in window only. A debugging Chrome opens extra
    // windows and trips Google's "not a robot" check.
    keyboard_scout(prompt)
}

fn debug_port_open() -> bool {
    TcpStream::connect_timeout(
        &format!("127.0.0.1:{DEBUG_PORT}").parse().unwrap(),
        Duration::from_millis(400),
    )
    .is_ok()
}

fn wait_for_port(limit: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if debug_port_open() {
            return true;
        }
        thread::sleep(Duration::from_millis(400));
    }
    false
}

fn browser_running() -> bool {
    process_running("chrome.exe") || process_running("msedge.exe")
}

fn process_running(image: &str) -> bool {
    let output = Command::new("tasklist")
        .args(["/FI", &format!("IMAGENAME eq {image}"), "/NH"])
        .output();
    match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout)
            .to_ascii_lowercase()
            .contains(&image.to_ascii_lowercase()),
        Err(_) => false,
    }
}

fn launch_browser_with_debugging() {
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let candidates = [
        (
            PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            PathBuf::from(&local).join(r"Google\Chrome\User Data"),
        ),
        (
            PathBuf::from(&local).join(r"Google\Chrome\Application\chrome.exe"),
            PathBuf::from(&local).join(r"Google\Chrome\User Data"),
        ),
        (
            PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
            PathBuf::from(&local).join(r"Microsoft\Edge\User Data"),
        ),
        (
            PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
            PathBuf::from(&local).join(r"Microsoft\Edge\User Data"),
        ),
    ];
    let Some((exe, profile)) = candidates.into_iter().find(|(exe, _)| exe.exists()) else {
        return;
    };
    let _ = Command::new(exe)
        .arg(format!("--remote-debugging-port={DEBUG_PORT}"))
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(GEMINI_URL)
        .spawn();
}

fn cdp_scout(prompt: &str) -> Result<String, String> {
    let page = cdp_http("PUT", &format!("/json/new?{GEMINI_URL}"))
        .or_else(|_| cdp_http("GET", &format!("/json/new?{GEMINI_URL}")))?;
    let parsed: Value = serde_json::from_str(page.trim()).map_err(|error| {
        format!("Chrome did not return a debuggable page ({error}).")
    })?;
    let ws_url = parsed
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| "Chrome did not provide a page websocket.".to_string())?;
    let mut ws = WsClient::connect(ws_url)?;
    let mut id = 1_i64;

    cdp_call(&mut ws, &mut id, "Page.bringToFront", json!({}))?;
    cdp_call(
        &mut ws,
        &mut id,
        "Page.navigate",
        json!({ "url": GEMINI_URL }),
    )?;

    let point = wait_for_input(&mut ws, &mut id)?;
    cdp_click(&mut ws, &mut id, point.x, point.y)?;
    thread::sleep(Duration::from_millis(250));
    cdp_key(&mut ws, &mut id, "a", "KeyA", 65, true)?;
    thread::sleep(Duration::from_millis(80));

    let inserted = cdp_call(
        &mut ws,
        &mut id,
        "Input.insertText",
        json!({ "text": prompt }),
    );
    if inserted.is_err() || !cdp_field_has_prompt(&mut ws, &mut id) {
        clipboard_write(prompt.to_string())?;
        cdp_key(&mut ws, &mut id, "v", "KeyV", 86, true)?;
    }
    if !cdp_field_has_prompt(&mut ws, &mut id) {
        return Err(
            "Found Gemini's input, but the morning prompt did not land in it. Nothing was submitted."
                .into(),
        );
    }
    thread::sleep(Duration::from_millis(200));
    cdp_key(&mut ws, &mut id, "Enter", "Enter", 13, false)?;

    wait_for_reply(&mut ws, &mut id, prompt)
}

struct InputPoint {
    x: f64,
    y: f64,
}

fn wait_for_input(ws: &mut WsClient, id: &mut i64) -> Result<InputPoint, String> {
    let mut last_error = "Gemini message box was not found.".to_string();
    for _ in 0..20 {
        match eval(ws, id, FIND_INPUT_JS) {
            Ok(value) => {
                if value.get("ok").and_then(Value::as_bool) == Some(true) {
                    let x = value.get("x").and_then(Value::as_f64).unwrap_or(0.0);
                    let y = value.get("y").and_then(Value::as_f64).unwrap_or(0.0);
                    if x > 0.0 && y > 0.0 {
                        return Ok(InputPoint { x, y });
                    }
                }
                if let Some(error) = value.get("error").and_then(Value::as_str) {
                    last_error = error.to_string();
                }
            }
            Err(error) => last_error = error,
        }
        thread::sleep(Duration::from_millis(1000));
    }
    if let Ok(value) = eval(ws, id, SIGNED_OUT_JS) {
        if value.get("signedOut").and_then(Value::as_bool) == Some(true) {
            return Err(
                "Gemini opened, but this browser profile is not signed in. Open gemini.google.com once in that browser, then try again."
                    .into(),
            );
        }
    }
    Err(format!(
        "{last_error} Retried for 20 seconds. Gemini's page layout may have changed."
    ))
}

fn wait_for_reply(ws: &mut WsClient, id: &mut i64, prompt: &str) -> Result<String, String> {
    let start = Instant::now();
    let mut last_text = String::new();
    let mut stable_hits = 0_u8;
    let mut last_error = "Gemini did not show a reply.".to_string();

    let mut last_generating = true;
    while start.elapsed() < Duration::from_secs(240) {
        thread::sleep(Duration::from_secs(2));
        let value = match eval(ws, id, READ_REPLY_JS) {
            Ok(value) => value,
            Err(error) => {
                last_error = error;
                continue;
            }
        };
        let text = value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let generating = value.get("generating").and_then(Value::as_bool) == Some(true);
        last_generating = generating;
        if generating || text.is_empty() || text == prompt.trim() || text.len() < 40 {
            last_error = if generating {
                "Gemini is still writing.".to_string()
            } else {
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("Waiting for Gemini's reply.")
                    .to_string()
            };
            stable_hits = 0;
            continue;
        }
        if text == last_text {
            stable_hits += 1;
            if stable_hits >= 2 {
                return Ok(text);
            }
        } else {
            stable_hits = 0;
            last_text = text;
        }
    }

    if last_text.len() >= 40 && !last_generating {
        return Ok(last_text);
    }
    Err(format!(
        "Gemini was still writing, so Daylight left the chat alone. {last_error}"
    ))
}

fn eval(ws: &mut WsClient, id: &mut i64, expression: &str) -> Result<Value, String> {
    let result = cdp_call(
        ws,
        id,
        "Runtime.evaluate",
        json!({
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": true,
        }),
    )?;
    let value = result
        .pointer("/result/result/value")
        .cloned()
        .or_else(|| result.pointer("/result/value").cloned());
    if let Some(value) = value {
        return Ok(value);
    }
    let description = result
        .pointer("/result/exceptionDetails/text")
        .and_then(Value::as_str)
        .unwrap_or("Gemini page script failed.");
    Err(description.to_string())
}

fn cdp_field_has_prompt(ws: &mut WsClient, id: &mut i64) -> bool {
    let Ok(value) = eval(ws, id, ACTIVE_FIELD_JS) else {
        return false;
    };
    value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .contains(PROMPT_MARKER)
}

fn cdp_click(ws: &mut WsClient, id: &mut i64, x: f64, y: f64) -> Result<(), String> {
    for event_type in ["mouseMoved", "mousePressed", "mouseReleased"] {
        cdp_call(
            ws,
            id,
            "Input.dispatchMouseEvent",
            json!({
                "type": event_type,
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
        )?;
    }
    Ok(())
}

fn cdp_key(
    ws: &mut WsClient,
    id: &mut i64,
    key: &str,
    code: &str,
    vk: u32,
    ctrl: bool,
) -> Result<(), String> {
    let modifiers = if ctrl { 2 } else { 0 };
    if ctrl {
        cdp_call(
            ws,
            id,
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyDown",
                "modifiers": 2,
                "key": "Control",
                "code": "ControlLeft",
                "windowsVirtualKeyCode": 17,
                "nativeVirtualKeyCode": 17,
            }),
        )?;
    }
    cdp_call(
        ws,
        id,
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyDown",
            "modifiers": modifiers,
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        }),
    )?;
    cdp_call(
        ws,
        id,
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyUp",
            "modifiers": modifiers,
            "key": key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        }),
    )?;
    if ctrl {
        cdp_call(
            ws,
            id,
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": "Control",
                "code": "ControlLeft",
                "windowsVirtualKeyCode": 17,
                "nativeVirtualKeyCode": 17,
            }),
        )?;
    }
    Ok(())
}

fn cdp_call(ws: &mut WsClient, id: &mut i64, method: &str, params: Value) -> Result<Value, String> {
    let current = *id;
    *id += 1;
    let message = json!({ "id": current, "method": method, "params": params });
    ws.send_text(&message.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if Instant::now() > deadline {
            return Err(format!("Timed out waiting for Chrome ({method})."));
        }
        let raw = match ws.read_text() {
            Ok(raw) => raw,
            Err(error) => {
                if error == "timeout" {
                    continue;
                }
                return Err(error);
            }
        };
        let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        if value.get("id").and_then(Value::as_i64) != Some(current) {
            continue;
        }
        if let Some(error) = value.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Chrome DevTools call failed.");
            return Err(message.to_string());
        }
        return Ok(value);
    }
}

fn cdp_http(method: &str, path: &str) -> Result<String, String> {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{DEBUG_PORT}"))
        .map_err(|_| "Chrome debugging port is not open.".to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .map_err(|error| error.to_string())?;
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{DEBUG_PORT}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    let _ = stream.read_to_end(&mut bytes);
    let text = String::from_utf8_lossy(&bytes);
    let status_ok = text.lines().next().unwrap_or("").contains("200")
        || text.lines().next().unwrap_or("").contains("201");
    if !status_ok {
        return Err(format!(
            "Could not open a Gemini tab ({})",
            text.lines().next().unwrap_or("no response")
        ));
    }
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").trim().to_string();
    if body.is_empty() {
        return Err("Chrome returned an empty debugging response.".into());
    }
    Ok(body)
}

struct WsClient {
    stream: TcpStream,
    pending: Vec<u8>,
}

impl WsClient {
    fn connect(ws_url: &str) -> Result<Self, String> {
        let rest = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| format!("Unexpected Chrome socket URL: {ws_url}"))?;
        let (host, path) = rest
            .split_once('/')
            .ok_or_else(|| format!("Unexpected Chrome socket URL: {ws_url}"))?;
        let host = if host.starts_with("[::1]") {
            host.replacen("[::1]", "127.0.0.1", 1)
        } else {
            host.to_string()
        };
        let mut stream = TcpStream::connect(&host).map_err(|error| error.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .map_err(|error| error.to_string())?;
        stream
            .set_nodelay(true)
            .map_err(|error| error.to_string())?;
        let request = format!(
            "GET /{path} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|error| error.to_string())?;
        let mut pending = Vec::new();
        let header = read_http_header(&mut stream, &mut pending)?;
        if !header.contains("101") {
            return Err("Chrome rejected the debugging connection.".into());
        }
        Ok(Self { stream, pending })
    }

    fn send_text(&mut self, text: &str) -> Result<(), String> {
        let payload = text.as_bytes();
        let mask = [0x21_u8, 0x43, 0x65, 0x87];
        let mut frame = Vec::new();
        frame.push(0x81);
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | len as u8);
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(index, byte)| byte ^ mask[index % 4]));
        self.stream
            .write_all(&frame)
            .map_err(|error| error.to_string())
    }

    fn read_text(&mut self) -> Result<String, String> {
        loop {
            let (opcode, payload) = self.read_frame()?;
            match opcode {
                0x1 => {
                    return String::from_utf8(payload)
                        .map_err(|_| "Chrome sent a non-text debugging frame.".to_string());
                }
                0x8 => return Err("Chrome closed the debugging connection.".into()),
                0x9 => {
                    self.send_pong(&payload)?;
                }
                0xA => {}
                _ => {}
            }
        }
    }

    fn send_pong(&mut self, payload: &[u8]) -> Result<(), String> {
        let mask = [0x11_u8, 0x22, 0x33, 0x44];
        let mut frame = vec![0x8A, 0x80 | payload.len() as u8];
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(index, byte)| byte ^ mask[index % 4]));
        self.stream
            .write_all(&frame)
            .map_err(|error| error.to_string())
    }

    fn read_frame(&mut self) -> Result<(u8, Vec<u8>), String> {
        let mut header = [0_u8; 2];
        self.read_exact(&mut header)?;
        let opcode = header[0] & 0x0F;
        let masked = header[1] & 0x80 != 0;
        let mut len = (header[1] & 0x7F) as u64;
        if len == 126 {
            let mut extra = [0_u8; 2];
            self.read_exact(&mut extra)?;
            len = u16::from_be_bytes(extra) as u64;
        } else if len == 127 {
            let mut extra = [0_u8; 8];
            self.read_exact(&mut extra)?;
            len = u64::from_be_bytes(extra);
        }
        if len > 8_000_000 {
            return Err("Chrome debugging frame was too large.".into());
        }
        let mask = if masked {
            let mut mask = [0_u8; 4];
            self.read_exact(&mut mask)?;
            Some(mask)
        } else {
            None
        };
        let mut payload = vec![0_u8; len as usize];
        if len > 0 {
            self.read_exact(&mut payload)?;
        }
        if let Some(mask) = mask {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
        }
        Ok((opcode, payload))
    }

    fn read_exact(&mut self, output: &mut [u8]) -> Result<(), String> {
        let mut filled = 0;
        while filled < output.len() {
            if !self.pending.is_empty() {
                let take = (output.len() - filled).min(self.pending.len());
                output[filled..filled + take].copy_from_slice(&self.pending[..take]);
                self.pending.drain(..take);
                filled += take;
                continue;
            }
            let mut buf = [0_u8; 8192];
            match self.stream.read(&mut buf) {
                Ok(0) => return Err("Chrome closed the debugging connection.".into()),
                Ok(count) => self.pending.extend_from_slice(&buf[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut
                    || error.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    if filled == 0 {
                        return Err("timeout".into());
                    }
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        Ok(())
    }
}

fn read_http_header(stream: &mut TcpStream, pending: &mut Vec<u8>) -> Result<String, String> {
    let mut collected = Vec::new();
    let mut buf = [0_u8; 1024];
    loop {
        if let Some(index) = collected.windows(4).position(|window| window == b"\r\n\r\n") {
            let header = String::from_utf8_lossy(&collected[..index + 4]).to_string();
            pending.extend_from_slice(&collected[index + 4..]);
            return Ok(header);
        }
        match stream.read(&mut buf) {
            Ok(0) => return Err("Chrome closed the debugging connection.".into()),
            Ok(count) => collected.extend_from_slice(&buf[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                return Err("Timed out connecting to Chrome.".into());
            }
            Err(error) => return Err(error.to_string()),
        }
        if collected.len() > 64_000 {
            return Err("Chrome debugging handshake was too large.".into());
        }
    }
}

fn keyboard_scout(prompt: &str) -> Result<String, String> {
    let status = Command::new("cmd")
        .args(["/C", "start", "", GEMINI_URL])
        .status()
        .map_err(|error| format!("Could not open the browser: {error}"))?;
    if !status.success() {
        return Err("Could not open gemini.google.com in the default browser.".into());
    }

    let hwnd = wait_for_gemini_window(Duration::from_secs(40))?;
    thread::sleep(Duration::from_millis(700));
    let rect = reveal_gemini(hwnd)?;
    focus_window(hwnd);
    thread::sleep(Duration::from_millis(200));
    // The Restore pages bubble sits in the top-right corner. Dismiss it before the field click.
    if restore_bubble_visible(&rect) {
        let _ = send_hotkey("escape".into());
        thread::sleep(Duration::from_millis(250));
    }
    let (input_x, input_y, stop_x, stop_y) = half_screen_points(&rect);
    focus_window(hwnd);
    click_at(input_x, input_y)?;
    thread::sleep(Duration::from_millis(200));

    let pasted = paste_into_spot(hwnd, input_x, input_y, prompt).unwrap_or(false)
        || paste_into_spot(hwnd, input_x, input_y, prompt).unwrap_or(false);
    if !pasted {
        return Err(
            "Gemini is open on the right, but the prompt did not appear in the Ask Gemini field. Nothing was submitted."
                .into(),
        );
    }

    // The check above selects the whole prompt. Click the text, then Enter sends it.
    focus_window(hwnd);
    thread::sleep(Duration::from_millis(150));
    click_at(input_x, input_y)?;
    thread::sleep(Duration::from_millis(150));
    send_hotkey("enter".into())?;
    wait_for_keyboard_reply(hwnd, &rect, prompt, stop_x, stop_y)
}

/// Half-screen Gemini keeps the Ask Gemini bar just above the bottom edge.
/// These offsets are from that placed window, not from a screen search.
fn half_screen_points(rect: &WinRect) -> (i32, i32, i32, i32) {
    let width = rect.right - rect.left;
    let input_x = rect.left + (width as f64 * 0.42) as i32;
    let input_y = rect.bottom - 56;
    let stop_x = rect.right - 188;
    let stop_y = rect.bottom - 56;
    (input_x, input_y, stop_x, stop_y)
}

#[cfg(windows)]
fn restore_bubble_visible(rect: &WinRect) -> bool {
    let x = rect.right - 120;
    let y = rect.top + 90;
    match screen_color(x, y) {
        Some((red, green, blue)) => u32::from(red) + u32::from(green) + u32::from(blue) < 180,
        None => false,
    }
}

#[cfg(not(windows))]
fn restore_bubble_visible(_rect: &WinRect) -> bool {
    false
}

struct Composer {
    input_x: i32,
    input_y: i32,
    submit_x: i32,
    submit_y: i32,
}

#[cfg(windows)]
fn place_on_right_half(hwnd_value: isize) {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, ShowWindow, SystemParametersInfoW, HWND_TOP, SPI_GETWORKAREA, SW_RESTORE,
        SWP_SHOWWINDOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };
    let hwnd = HWND(hwnd_value as *mut _);
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
    }
    let mut work = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    if !ok {
        return;
    }
    let width = (work.right - work.left) / 2;
    let height = work.bottom - work.top;
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            work.left + width,
            work.top,
            width,
            height,
            SWP_SHOWWINDOW,
        );
    }
}

#[cfg(not(windows))]
fn place_on_right_half(_hwnd_value: isize) {}

#[cfg(windows)]
fn reveal_gemini(hwnd: isize) -> Result<WinRect, String> {
    place_on_right_half(hwnd);
    focus_window(hwnd);
    thread::sleep(Duration::from_millis(300));
    window_rect(hwnd)
}

#[cfg(not(windows))]
fn reveal_gemini(_hwnd: isize) -> Result<WinRect, String> {
    Err("The Gemini browser scout currently runs on Windows.".into())
}

#[cfg(windows)]
fn page_is_visible(rect: &WinRect) -> bool {
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let mid_x = rect.left + width / 2;
    let points = [
        (rect.left + width * 30 / 100, rect.top + height * 50 / 100),
        (mid_x, rect.top + height * 50 / 100),
        (mid_x, rect.top + height * 62 / 100),
    ];
    points.iter().any(|(x, y)| match screen_color(*x, *y) {
        Some((red, green, blue)) => u32::from(red) + u32::from(green) + u32::from(blue) > 500,
        None => false,
    })
}

#[cfg(windows)]
fn screen_color(x: i32, y: i32) -> Option<(u8, u8, u8)> {
    use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
    let hdc = unsafe { GetDC(None) };
    if hdc.is_invalid() {
        return None;
    }
    let color = unsafe { GetPixel(hdc, x, y) };
    let _ = unsafe { ReleaseDC(None, hdc) };
    if color.0 == u32::MAX {
        return None;
    }
    Some((
        (color.0 & 0xFF) as u8,
        ((color.0 >> 8) & 0xFF) as u8,
        ((color.0 >> 16) & 0xFF) as u8,
    ))
}

#[cfg(windows)]
fn find_composer(window: &WinRect) -> Result<Composer, String> {
    let start = Instant::now();
    let mut last = "The Ask Gemini field was not visible.".to_string();
    while start.elapsed() < Duration::from_secs(8) {
        match locate_composer(window) {
            Ok(composer) => return Ok(composer),
            Err(error) => last = error,
        }
        thread::sleep(Duration::from_millis(400));
    }
    Err(last)
}

#[cfg(not(windows))]
fn find_composer(_window: &WinRect) -> Result<Composer, String> {
    Err("The Gemini browser scout currently runs on Windows.".into())
}

/// The Ask Gemini strip is the wide white pill along the bottom of the page.
/// Its right end is the send button. Finding that pill survives the window moving.
#[cfg(windows)]
fn locate_composer(window: &WinRect) -> Result<Composer, String> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };

    let mut work = RECT::default();
    let have_work = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    let area_left = if have_work { work.left.max(window.left) } else { window.left } + 16;
    let area_right = if have_work { work.right.min(window.right) } else { window.right } - 16;
    let area_bottom = if have_work { work.bottom.min(window.bottom) } else { window.bottom } - 8;
    // On the half-screen page the Ask Gemini pill sits just above the taskbar.
    let area_top = area_bottom - 280;
    if area_right - area_left < 400 || area_bottom - area_top < 120 {
        return Err("The Gemini window is too small to find the message field.".into());
    }

    let hdc = unsafe { GetDC(None) };
    if hdc.is_invalid() {
        return Err("Could not look at the Gemini window.".into());
    }

    let span = area_right - area_left;
    let min_width = (span as f64 * 0.28).max(180.0) as i32;
    let max_width = (span as f64 * 0.92) as i32;
    let mut rows: Vec<(i32, i32, i32)> = Vec::new();
    let mut y = area_bottom;
    while y > area_top {
        let mut run_start: Option<i32> = None;
        let mut best: Option<(i32, i32)> = None;
        let mut x = area_left;
        while x <= area_right {
            let inside = x < area_right && is_pill_white(unsafe { GetPixel(hdc, x, y) }.0);
            if inside {
                if run_start.is_none() {
                    run_start = Some(x);
                }
            } else if let Some(start) = run_start.take() {
                let width = x - start;
                let clear_of_edges = start > area_left + 24 && x < area_right - 8;
                if clear_of_edges && width >= min_width && width <= max_width {
                    let replace = match best {
                        Some((start, end)) => width > end - start,
                        None => true,
                    };
                    if replace {
                        best = Some((start, x));
                    }
                }
            }
            x += 4;
        }
        if let Some((left, right)) = best {
            rows.push((y, left, right));
        }
        y -= 3;
    }
    let _ = unsafe { ReleaseDC(None, hdc) };

    let Some((anchor_y, _, _)) = rows.iter().copied().max_by_key(|(y, _, _)| *y) else {
        return Err(
            "Gemini is open, but the white message field was not visible. Nothing was submitted."
                .into(),
        );
    };
    let band: Vec<(i32, i32, i32)> = rows
        .into_iter()
        .filter(|(y, _, _)| (anchor_y - *y).abs() <= 36)
        .collect();
    let (_, left, right) = band
        .iter()
        .max_by_key(|(_, left, right)| right - left)
        .copied()
        .unwrap_or(band[band.len() / 2]);
    let input_y = band.iter().map(|(y, _, _)| *y).sum::<i32>() / band.len() as i32;
    let width = right - left;
    Ok(Composer {
        // Left portion is the text. The right end is Flash, the mic, or send.
        input_x: left + width * 3 / 10,
        input_y,
        submit_x: right - 34,
        submit_y: input_y,
    })
}

fn is_pill_white(color: u32) -> bool {
    if color == u32::MAX {
        return false;
    }
    let red = color & 0xFF;
    let green = (color >> 8) & 0xFF;
    let blue = (color >> 16) & 0xFF;
    red > 248 && green > 248 && blue > 248
}

/// Click a candidate composer spot, paste, and confirm the prompt is actually in the field.
fn paste_into_spot(hwnd: isize, x: i32, y: i32, prompt: &str) -> Result<bool, String> {
    focus_window(hwnd);
    thread::sleep(Duration::from_millis(150));
    click_at(x, y)?;
    thread::sleep(Duration::from_millis(180));
    click_at(x, y)?;
    thread::sleep(Duration::from_millis(180));
    send_hotkey("ctrl+a".into())?;
    thread::sleep(Duration::from_millis(60));
    clipboard_write(prompt.to_string())?;
    send_hotkey("ctrl+v".into())?;
    thread::sleep(Duration::from_millis(350));
    Ok(selection_has_prompt())
}

fn selection_has_prompt() -> bool {
    if send_hotkey("ctrl+a".into()).is_err() {
        return false;
    }
    thread::sleep(Duration::from_millis(80));
    if send_hotkey("ctrl+c".into()).is_err() {
        return false;
    }
    thread::sleep(Duration::from_millis(180));
    clipboard_read()
        .unwrap_or_default()
        .contains(PROMPT_MARKER)
}

fn wait_for_keyboard_reply(
    hwnd: isize,
    rect: &WinRect,
    prompt: &str,
    submit_x: i32,
    submit_y: i32,
) -> Result<String, String> {
    let start = Instant::now();
    let mut saw_stop = false;
    let mut last_reply = String::new();
    let mut stable_hits = 0_u8;
    while start.elapsed() < Duration::from_secs(240) {
        thread::sleep(Duration::from_secs(2));
        let stopping = submit_button_is_stop(submit_x, submit_y);
        if stopping {
            saw_stop = true;
            stable_hits = 0;
            last_reply.clear();
            continue;
        }
        if !saw_stop {
            if start.elapsed() > Duration::from_secs(25) {
                return Err(
                    "Clicked send, but Gemini did not start writing. Nothing was copied.".into(),
                );
            }
            continue;
        }
        scroll_chat_to_bottom(hwnd, rect);
        let page = read_page(hwnd, rect).unwrap_or_default();
        let reply = clean_reply(&reply_after_prompt(&page, prompt));
        if reply.len() < 80 {
            stable_hits = 0;
            continue;
        }
        if reply == last_reply {
            stable_hits += 1;
            if stable_hits >= 2 {
                return Ok(reply);
            }
        } else {
            stable_hits = 0;
            last_reply = reply;
        }
    }
    Err(
        "Gemini was still writing, so Daylight did not copy the chat. Leave the Gemini window visible and press Refresh."
            .into(),
    )
}

fn scroll_chat_to_bottom(hwnd: isize, rect: &WinRect) {
    focus_window(hwnd);
    let x = rect.left + ((rect.right - rect.left) as f64 * 0.12) as i32;
    let y = rect.top + ((rect.bottom - rect.top) as f64 * 0.42) as i32;
    let _ = click_at(x, y);
    thread::sleep(Duration::from_millis(80));
    if let Ok(mut enigo) = Enigo::new(&Settings::default()) {
        let _ = enigo.key(Key::End, Direction::Click);
        let _ = enigo.scroll(12, Axis::Vertical);
    }
}

/// The send arrow becomes a solid dark square while Gemini is writing.
#[cfg(windows)]
fn submit_button_is_stop(x: i32, y: i32) -> bool {
    use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
    let hdc = unsafe { GetDC(None) };
    if hdc.is_invalid() {
        return false;
    }
    let mut dark = 0_i32;
    let mut seen = 0_i32;
    for dy in -8..=8 {
        for dx in -8..=8 {
            let color = unsafe { GetPixel(hdc, x + dx, y + dy) };
            if color.0 == u32::MAX {
                continue;
            }
            seen += 1;
            let red = color.0 & 0xFF;
            let green = (color.0 >> 8) & 0xFF;
            let blue = (color.0 >> 16) & 0xFF;
            if red + green + blue < 150 {
                dark += 1;
            }
        }
    }
    let _ = unsafe { ReleaseDC(None, hdc) };
    seen > 40 && dark * 2 >= seen
}

#[cfg(not(windows))]
fn submit_button_is_stop(_x: i32, _y: i32) -> bool {
    false
}

fn read_page(hwnd: isize, rect: &WinRect) -> Result<String, String> {
    focus_window(hwnd);
    thread::sleep(Duration::from_millis(120));
    // Click the page margin, not the composer, so Ctrl+A selects the conversation.
    let x = rect.left + ((rect.right - rect.left) as f64 * 0.12) as i32;
    let y = rect.top + ((rect.bottom - rect.top) as f64 * 0.42) as i32;
    click_at(x, y)?;
    thread::sleep(Duration::from_millis(120));
    send_hotkey("ctrl+a".into())?;
    thread::sleep(Duration::from_millis(80));
    send_hotkey("ctrl+c".into())?;
    thread::sleep(Duration::from_millis(200));
    clipboard_read()
}

fn clean_reply(raw: &str) -> String {
    let joined = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !is_page_chrome(line))
        .collect::<Vec<_>>()
        .join("\n");
    let flat = squash_ws(&joined).to_ascii_lowercase();
    let stripped = [
        "gemini is ai and can make mistakes.",
        "ask gemini",
        "where should we start?",
        "gemini pro",
    ]
    .iter()
    .fold(flat, |text, noise| text.replace(noise, ""));
    let words = stripped.split_whitespace().count();
    if words < 12 {
        String::new()
    } else {
        joined
    }
}

fn is_page_chrome(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if matches!(lower.as_str(), "chat" | "task" | "send" | "stop" | "+") {
        return true;
    }
    let short = line.len() < 90;
    short
        && [
            "gemini is ai and can make mistakes",
            "ask gemini",
            "where should we start",
            "gemini pro",
        ]
        .iter()
        .any(|noise| lower.contains(noise))
}

fn reply_after_prompt(page: &str, prompt: &str) -> String {
    if let Some(index) = page.rfind(prompt) {
        return page[index + prompt.len()..].trim().to_string();
    }
    let flat_page = squash_ws(page);
    let flat_prompt = squash_ws(prompt);
    if let Some(index) = flat_page.rfind(&flat_prompt) {
        return flat_page[index + flat_prompt.len()..].trim().to_string();
    }
    String::new()
}

fn squash_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(windows)]
fn wait_for_gemini_window(limit: Duration) -> Result<isize, String> {
    let start = Instant::now();
    let mut sole_chrome: Option<isize> = None;
    while start.elapsed() < limit {
        let found = find_browser_window();
        // A title containing "Gemini" is enough. Do not wait for the page color.
        if let Some(hwnd) = found.gemini {
            return Ok(hwnd);
        }
        if found.chrome_count == 1 {
            sole_chrome = found.chrome;
        }
        if start.elapsed() > Duration::from_secs(8) {
            if let Some(hwnd) = sole_chrome {
                return Ok(hwnd);
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
    Err(
        "Opened Gemini, but no Gemini window appeared. Leave the browser visible and try again."
            .into(),
    )
}

#[cfg(not(windows))]
fn wait_for_gemini_window(_limit: Duration) -> Result<isize, String> {
    Err("The Gemini browser scout currently runs on Windows.".into())
}

struct BrowserWindows {
    gemini: Option<isize>,
    chrome: Option<isize>,
    chrome_count: u32,
}

#[cfg(windows)]
fn find_browser_window() -> BrowserWindows {
    use std::sync::Mutex;
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, IsWindowVisible,
    };

    static FOUND: Mutex<BrowserWindows> = Mutex::new(BrowserWindows {
        gemini: None,
        chrome: None,
        chrome_count: 0,
    });
    if let Ok(mut slot) = FOUND.lock() {
        *slot = BrowserWindows {
            gemini: None,
            chrome: None,
            chrome_count: 0,
        };
    }
    unsafe extern "system" fn visit(hwnd: HWND, _lparam: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd).as_bool() {
            let mut buf = [0_u16; 512];
            let len = GetWindowTextW(hwnd, &mut buf);
            if len > 0 {
                let title = String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase();
                if let Ok(mut slot) = FOUND.lock() {
                    if title.contains("gemini") {
                        slot.gemini = Some(hwnd.0 as isize);
                        return BOOL(0);
                    }
                    if title.contains("google chrome") {
                        slot.chrome = Some(hwnd.0 as isize);
                        slot.chrome_count += 1;
                    }
                }
            }
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(0));
    }
    FOUND.lock().map(|slot| BrowserWindows {
        gemini: slot.gemini,
        chrome: slot.chrome,
        chrome_count: slot.chrome_count,
    }).unwrap_or(BrowserWindows {
        gemini: None,
        chrome: None,
        chrome_count: 0,
    })
}

#[cfg(not(windows))]
fn find_gemini_window() -> Option<isize> {
    None
}

struct WinRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[cfg(windows)]
fn window_rect(hwnd: isize) -> Result<WinRect, String> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let mut rect = RECT::default();
    unsafe {
        GetWindowRect(HWND(hwnd as *mut _), &mut rect).map_err(|error| error.to_string())?;
    }
    Ok(WinRect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    })
}

#[cfg(not(windows))]
fn window_rect(_hwnd: isize) -> Result<WinRect, String> {
    Err("The Gemini browser scout currently runs on Windows.".into())
}

#[cfg(windows)]
fn focus_window(hwnd_value: isize) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
        SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
    };
    let hwnd = HWND(hwnd_value as *mut _);
    unsafe {
        let show = if IsIconic(hwnd).as_bool() {
            SW_RESTORE
        } else {
            SW_SHOW
        };
        let _ = ShowWindow(hwnd, show);
        let foreground = GetForegroundWindow();
        let foreground_thread = GetWindowThreadProcessId(foreground, None);
        let current_thread = GetCurrentThreadId();
        if foreground_thread != 0 && foreground_thread != current_thread {
            let _ = AttachThreadInput(current_thread, foreground_thread, true);
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = AttachThreadInput(current_thread, foreground_thread, false);
        } else {
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(not(windows))]
fn focus_window(_hwnd: isize) {}

const ACTIVE_FIELD_JS: &str = r#"(() => {
  const el = document.activeElement;
  const text = el ? (el.innerText || el.value || "") : "";
  return { text: String(text).slice(0, 180) };
})()"#;

const FIND_INPUT_JS: &str = r#"(() => {
  function deepAll(selector) {
    const out = [];
    const visit = (root) => {
      if (!root || !root.querySelectorAll) return;
      root.querySelectorAll(selector).forEach((el) => out.push(el));
      root.querySelectorAll("*").forEach((el) => {
        if (el.shadowRoot) visit(el.shadowRoot);
      });
    };
    visit(document);
    return out;
  }
  function visible(el) {
    const rect = el.getBoundingClientRect();
    const style = getComputedStyle(el);
    return rect.width > 40 && rect.height > 12 && rect.bottom > 0 && rect.top < innerHeight
      && style.visibility !== "hidden" && style.display !== "none";
  }
  const selectors = [
    "rich-textarea .ql-editor",
    "div.ql-editor[contenteditable='true']",
    "div[contenteditable='true'][aria-label]",
    "div[contenteditable='true'][role='textbox']",
    "div[role='textbox']",
    "textarea"
  ];
  for (const selector of selectors) {
    const nodes = deepAll(selector).filter(visible);
    if (!nodes.length) continue;
    const el = nodes[nodes.length - 1];
    el.focus();
    const rect = el.getBoundingClientRect();
    return { ok: true, selector, x: rect.left + rect.width / 2, y: rect.top + Math.min(rect.height / 2, 24) };
  }
  return { ok: false, error: "Gemini message box was not found." };
})()"#;

const SIGNED_OUT_JS: &str = r#"(() => {
  const text = (document.body && document.body.innerText || "").slice(0, 2500).toLowerCase();
  return { signedOut: text.includes("sign in") && !text.includes("send message") };
})()"#;

const READ_REPLY_JS: &str = r#"(() => {
  function deepAll(selector) {
    const out = [];
    const visit = (root) => {
      if (!root || !root.querySelectorAll) return;
      root.querySelectorAll(selector).forEach((el) => out.push(el));
      root.querySelectorAll("*").forEach((el) => {
        if (el.shadowRoot) visit(el.shadowRoot);
      });
    };
    visit(document);
    return out;
  }
  const selectors = [
    "model-response",
    ".model-response-text",
    "message-content",
    "[data-message-author-role='model']",
    ".markdown"
  ];
  let texts = [];
  let used = "";
  for (const selector of selectors) {
    const chunk = deepAll(selector)
      .map((node) => (node.innerText || "").trim())
      .filter((text) => text.length > 20);
    if (chunk.length) {
      texts = chunk;
      used = selector;
      break;
    }
  }
  const generating = deepAll("button").some((button) => {
    const label = ((button.getAttribute("aria-label") || "") + " " + (button.innerText || "")).toLowerCase();
    const rect = button.getBoundingClientRect();
    return label.includes("stop") && rect.width > 0 && rect.height > 0;
  });
  const text = texts.length ? texts[texts.length - 1] : "";
  if (!text) return { ok: false, text: "", generating, error: "Gemini reply element was not found.", selector: used };
  return { ok: true, text, generating, selector: used, count: texts.length };
})()"#;
