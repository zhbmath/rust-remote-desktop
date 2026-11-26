use crate::protocol::{ClickAction, ClientMessage, KeyAction, MouseButton};
use enigo::{
    Button, Coordinate,
    Direction::{Click, Press, Release},
    Enigo, Keyboard, Mouse, Settings,
};
use std::sync::Mutex;

// Platform-specific logical screen size detection
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
use windows::{
    foreground_window, get_cursor_pos, get_logical_screen_size, input_desktop_name,
    is_process_elevated, thread_desktop_name, window_at_point, window_process_elevated,
};

/// Cursor verification is only implemented on Windows; elsewhere it is a no-op.
#[cfg(not(target_os = "windows"))]
fn get_cursor_pos() -> Option<(i32, i32)> {
    None
}

#[cfg(not(target_os = "windows"))]
fn window_at_point(_x: i32, _y: i32) -> Option<(isize, String)> {
    None
}

#[cfg(not(target_os = "windows"))]
fn foreground_window() -> Option<(isize, String)> {
    None
}

#[cfg(not(target_os = "windows"))]
fn thread_desktop_name() -> Option<String> {
    None
}

#[cfg(not(target_os = "windows"))]
fn input_desktop_name() -> Option<String> {
    None
}

#[cfg(not(target_os = "windows"))]
fn is_process_elevated() -> Option<bool> {
    None
}

#[cfg(not(target_os = "windows"))]
fn window_process_elevated(_hwnd: isize) -> Option<bool> {
    None
}

/// One-line session state, printed when injection does not reach the desktop.
/// `desktop` is the desktop we are attached to, `input` the one receiving input;
/// they differ when the workstation is locked or we run in another window
/// station. `elevated` tells whether UIPI could be blocking us.
fn session_diag() -> String {
    let desk = thread_desktop_name().unwrap_or_else(|| "?".into());
    let input = input_desktop_name().unwrap_or_else(|| "?".into());
    let elevated = match is_process_elevated() {
        Some(true) => "yes",
        Some(false) => "no",
        None => "?",
    };
    let mut s = format!(
        "desktop=\"{}\", input desktop=\"{}\", elevated={}",
        desk, input, elevated
    );
    if desk != input {
        s.push_str(" [session not on the input desktop: locked / different window station -> SendInput is discarded]");
    }
    s
}

/// Truncate a window title so a long document name cannot flood the log.
fn short_title(s: &str) -> String {
    const MAX: usize = 60;
    if s.chars().count() <= MAX {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(MAX).collect();
        t.push('…');
        t
    }
}

/// Describe what is under the click point and which window has focus, e.g.
/// ` -> window "Notepad" (0x000A0B1C), foreground "Chrome_WidgetWin_1"`.
/// Returns an empty string when the platform cannot report it.
fn click_context(sx: i32, sy: i32) -> String {
    let mut out = String::new();
    if let Some((hwnd, title)) = window_at_point(sx, sy) {
        // UIPI: a non-elevated process cannot inject into an elevated window;
        // SendInput then fails silently, which is indistinguishable from "no
        // reaction" without this flag.
        let elev = match window_process_elevated(hwnd) {
            Some(true) => ", elevated",
            Some(false) => "",
            None => ", elevation unreadable",
        };
        out.push_str(&format!(
            " -> window \"{}\" (0x{:08X}{})",
            short_title(&title),
            hwnd as usize as u32,
            elev
        ));
    }
    if let Some((fhwnd, title)) = foreground_window() {
        // Input is dropped when the *foreground* window is higher integrity than
        // us, so its elevation matters as much as the click target's.
        let elev = match window_process_elevated(fhwnd) {
            Some(true) => ", elevated",
            Some(false) => "",
            None => ", elevation unreadable",
        };
        out.push_str(&format!(
            ", foreground \"{}\"{}",
            short_title(&title),
            elev
        ));
    }
    out
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux::get_logical_screen_size;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos::get_logical_screen_size;

static INPUT_SIMULATOR: Mutex<Option<InputSimulator>> = Mutex::new(None);

pub fn init_input(screen_width: u32, screen_height: u32) -> anyhow::Result<()> {
    let (logical_w, logical_h) = get_logical_screen_size();
    log!(
        "[input] physical: {}x{}, logical: {}x{}",
        screen_width, screen_height, logical_w, logical_h
    );
    // UIPI: a non-elevated process cannot inject input while an elevated window
    // (Task Manager, an admin console, UAC) is in the foreground. Windows drops
    // SendInput silently, so clicks stop working with no error anywhere.
    if is_process_elevated() == Some(false) {
        log!(
            "[input] running non-elevated: clicks are ignored while an elevated window is in the foreground (e.g. Task Manager / admin console); run as administrator to avoid this"
        );
    }
    let sim = InputSimulator::new(screen_width, screen_height, logical_w, logical_h)?;
    *INPUT_SIMULATOR.lock().unwrap() = Some(sim);
    Ok(())
}

pub fn handle_input_message(msg: ClientMessage) {
    if let Ok(mut guard) = INPUT_SIMULATOR.lock() {
        if let Some(sim) = guard.as_mut() {
            if let Err(e) = sim.handle_message(msg) {
                log!("[input] error: {:?}", e);
            }
        } else {
            log!(warn, "[input] dropped message: input simulator not initialized");
        }
    }
}

/// Local injection self-test (`--input-selftest`): feeds synthetic ClientMessages
/// through the exact same path a real click takes, then checks the OS cursor.
/// Proves whether enigo input reaches the desktop without needing a browser.
pub fn run_selftest() -> anyhow::Result<i32> {
    let (w, h) = get_logical_screen_size();
    init_input(w, h)?;
    log!("[selftest] session: {}", session_diag());

    // If the cursor moves on its own (a remote-viewer session, a touchpad, or
    // someone at the machine), our injected positions get overridden and the
    // positional checks are meaningless. Detect that up front.
    let external = {
        let a = get_cursor_pos();
        std::thread::sleep(std::time::Duration::from_millis(90));
        let b = get_cursor_pos();
        match (a, b) {
            (Some(a), Some(b)) => (a.0 - b.0).abs() > 2 || (a.1 - b.1).abs() > 2,
            _ => false,
        }
    };
    if external {
        log!(
            warn,
            "[selftest] another input source is moving the cursor (remote viewer / touchpad?); positional results are unreliable. Stop touching the mouse / close the viewer and rerun."
        );
    }

    let start = get_cursor_pos();
    let points = [
        (w as i32 / 2, h as i32 / 2),
        (w as i32 / 4, h as i32 / 4),
        (3 * w as i32 / 4, 3 * h as i32 / 4),
    ];
    let mut ok = true;
    for (i, (x, y)) in points.iter().enumerate() {
        handle_input_message(ClientMessage::MouseMove { x: *x, y: *y });
        std::thread::sleep(std::time::Duration::from_millis(60));
        match get_cursor_pos() {
            Some((ax, ay)) => {
                let d = (ax - *x).abs().max((ay - *y).abs());
                log!(
                    "[selftest] move {} => cursor ({}, {}) expected ({}, {}) {}",
                    i,
                    ax,
                    ay,
                    x,
                    y,
                    if d <= 8 { "OK" } else { "MISMATCH" }
                );
                if d > 8 {
                    ok = false;
                }
            }
            None => {
                log!(warn, "[selftest] move {}: cannot read cursor position", i);
                ok = false;
            }
        }
    }
    let (cx, cy) = points[points.len() - 1];
    handle_input_message(ClientMessage::MouseClick {
        button: MouseButton::Left,
        x: cx,
        y: cy,
        action: ClickAction::Press,
    });
    handle_input_message(ClientMessage::MouseClick {
        button: MouseButton::Left,
        x: cx,
        y: cy,
        action: ClickAction::Release,
    });
    log!("[selftest] press/release pair sent at ({}, {})", cx, cy);
    if let Some((sx, sy)) = start {
        handle_input_message(ClientMessage::MouseMove { x: sx, y: sy });
    }
    if ok {
        log!("[selftest] PASS: injected input reached the desktop");
        Ok(0)
    } else if external {
        log!(
            warn,
            "[selftest] INCONCLUSIVE: cursor is controlled by another input source, cannot verify injection"
        );
        Ok(2)
    } else {
        log!(
            warn,
            "[selftest] FAIL: injected input did not reach the desktop ({})",
            session_diag()
        );
        Ok(1)
    }
}

fn button_label(b: &MouseButton) -> &'static str {
    match b {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
    }
}

fn button_bit(b: &MouseButton) -> u8 {
    match b {
        MouseButton::Left => 1,
        MouseButton::Right => 2,
        MouseButton::Middle => 4,
    }
}

pub struct InputSimulator {
    enigo: Enigo,
    screen_width: u32,
    screen_height: u32,
    logical_width: u32,
    logical_height: u32,
    client_width: u32,
    client_height: u32,
    /// Bitmask of buttons currently held down, used to detect lost release/press.
    pressed_mask: u8,
    /// Throttles the "injected input did not reach the desktop" warning.
    last_cursor_warn: Option<std::time::Instant>,
    /// Target of the previous click, checked on the next click so the OS has had
    /// time to apply the move (no sleeping in the input path).
    pending_click_target: Option<(i32, i32)>,
}

impl InputSimulator {
    pub fn new(
        screen_width: u32,
        screen_height: u32,
        logical_width: u32,
        logical_height: u32,
    ) -> anyhow::Result<Self> {
        let enigo = Enigo::new(&Settings::default())?;
        Ok(Self {
            enigo,
            screen_width,
            screen_height,
            logical_width,
            logical_height,
            client_width: screen_width,
            client_height: screen_height,
            pressed_mask: 0,
            last_cursor_warn: None,
            pending_click_target: None,
        })
    }

    pub fn update_client_size(&mut self, width: u32, height: u32) {
        self.client_width = width.max(1);
        self.client_height = height.max(1);
    }

    pub fn handle_message(&mut self, msg: ClientMessage) -> anyhow::Result<()> {
        // Clicks are logged at info: they are rare (a few per second at most) and
        // their absence in the log is otherwise indistinguishable from a lost event.
        match &msg {
            ClientMessage::MouseClick {
                button,
                x,
                y,
                action,
            } => {
                // Log what is under the target point so a "click does nothing"
                // report can be told apart from "click landed on the wrong
                // window / the client itself / another monitor".
                let (sx, sy) = self.map_coords(*x, *y);
                log!(
                    "[input] click {} {:?} at ({}, {}){}",
                    button_label(button),
                    action,
                    x,
                    y,
                    click_context(sx, sy)
                );
            }
            ClientMessage::MouseScroll { x, y, delta } => {
                log!(debug, "[input] scroll delta={} at ({}, {})", delta, x, y);
            }
            ClientMessage::Key { key, action } => {
                log!(debug, "[input] key {:?} {}", action, key);
            }
            _ => {}
        }

        match msg {
            ClientMessage::MouseMove { x, y } => {
                let (sx, sy) = self.map_coords(x, y);
                self.enigo.move_mouse(sx, sy, Coordinate::Abs)?;
                // No cursor verification here: moves arrive at up to 60/s and this
                // is the latency-critical path. Verification happens on clicks.
            }
            ClientMessage::MouseClick {
                button,
                x,
                y,
                action,
            } => {
                let (sx, sy) = self.map_coords(x, y);
                // Check the previous click before this move changes the cursor.
                self.verify_previous_click();
                self.enigo.move_mouse(sx, sy, Coordinate::Abs)?;
                let bit = button_bit(&button);
                let btn = match button {
                    MouseButton::Left => Button::Left,
                    MouseButton::Right => Button::Right,
                    MouseButton::Middle => Button::Middle,
                };
                match action {
                    ClickAction::Press => {
                        if self.pressed_mask & bit != 0 {
                            log!(
                                warn,
                                "[input] press while already down — an earlier release was lost"
                            );
                        }
                        self.pressed_mask |= bit;
                        self.enigo.button(btn, Press)?;
                        self.pending_click_target = Some((sx, sy));
                    }
                    ClickAction::Release => {
                        if self.pressed_mask & bit == 0 {
                            log!(warn, "[input] release without matching press");
                        }
                        self.pressed_mask &= !bit;
                        self.enigo.button(btn, Release)?;
                    }
                    ClickAction::Click => {
                        self.enigo.button(btn, Click)?;
                        self.pending_click_target = Some((sx, sy));
                    }
                }
            }
            ClientMessage::MouseScroll { x, y, delta } => {
                let (sx, sy) = self.map_coords(x, y);
                self.enigo.move_mouse(sx, sy, Coordinate::Abs)?;
                self.enigo.scroll(delta, enigo::Axis::Vertical)?;
            }
            ClientMessage::Key { key, action } => {
                self.handle_key(&key, action)?;
            }
            ClientMessage::Resize { width, height } => {
                self.update_client_size(width, height);
            }
            ClientMessage::Clipboard { .. } => {
                // Handled in webrtc_server.rs before reaching input handler
            }
            ClientMessage::Ping => {
                // Heartbeat from the page; nothing to do.
            }
        }
        Ok(())
    }

    /// Confirm that the OS cursor actually reached the previous click target.
    /// Called on the next click, so the OS has had time to apply the move and
    /// the input path never sleeps. If the cursor is not there, the OS is
    /// discarding our input (locked session, other window station, or UIPI).
    /// Throttled to at most one warning every 2s.
    fn verify_previous_click(&mut self) {
        let (sx, sy) = match self.pending_click_target.take() {
            Some(t) => t,
            None => return,
        };
        let (ax, ay) = match get_cursor_pos() {
            Some(p) => p,
            None => return,
        };
        // enigo works in logical coordinates; GetCursorPos may report physical
        // ones. Accept a match against either space (identical at 100% DPI).
        let px = (sx as f32 * self.screen_width as f32 / self.logical_width as f32).round() as i32;
        let py = (sy as f32 * self.screen_height as f32 / self.logical_height as f32).round() as i32;
        let near = |tx: i32, ty: i32| (ax - tx).abs() <= 8 && (ay - ty).abs() <= 8;
        if near(sx, sy) || near(px, py) {
            return;
        }
        let now = std::time::Instant::now();
        if let Some(prev) = self.last_cursor_warn {
            if now.duration_since(prev).as_secs_f32() < 2.0 {
                return;
            }
        }
        self.last_cursor_warn = Some(now);
        log!(
            warn,
            "[input] click: cursor at ({}, {}) but target was ({}, {}){} - injected input is not reaching the desktop [{}]",
            ax,
            ay,
            sx,
            sy,
            click_context(sx, sy),
            session_diag()
        );
    }

    fn map_coords(&self, cx: i32, cy: i32) -> (i32, i32) {
        let px = cx as f32 / self.client_width as f32 * self.screen_width as f32;
        let py = cy as f32 / self.client_height as f32 * self.screen_height as f32;
        let lx = px * self.logical_width as f32 / self.screen_width as f32;
        let ly = py * self.logical_height as f32 / self.screen_height as f32;
        (lx.max(0.0) as i32, ly.max(0.0) as i32)
    }

    fn handle_key(&mut self, key: &str, action: KeyAction) -> anyhow::Result<()> {
        use enigo::Key;

        let k = match key {
            "Enter" => Key::Return,
            "Escape" => Key::Escape,
            "Backspace" => Key::Backspace,
            "Tab" => Key::Tab,
            "Space" => Key::Space,
            "ArrowUp" => Key::UpArrow,
            "ArrowDown" => Key::DownArrow,
            "ArrowLeft" => Key::LeftArrow,
            "ArrowRight" => Key::RightArrow,
            "Shift" | "ShiftLeft" | "ShiftRight" => Key::Shift,
            "Control" | "ControlLeft" | "ControlRight" => Key::Control,
            "Alt" | "AltLeft" | "AltRight" => Key::Alt,
            "Meta" | "MetaLeft" | "MetaRight" | "OSLeft" | "OSRight" => Key::Meta,
            "CapsLock" => Key::CapsLock,
            "Delete" => Key::Delete,
            "Home" => Key::Home,
            "End" => Key::End,
            "PageUp" => Key::PageUp,
            "PageDown" => Key::PageDown,
            "F1" => Key::F1,
            "F2" => Key::F2,
            "F3" => Key::F3,
            "F4" => Key::F4,
            "F5" => Key::F5,
            "F6" => Key::F6,
            "F7" => Key::F7,
            "F8" => Key::F8,
            "F9" => Key::F9,
            "F10" => Key::F10,
            "F11" => Key::F11,
            "F12" => Key::F12,
            s if s.len() == 1 => Key::Unicode(s.chars().next().unwrap()),
            _ => {
                return Ok(());
            }
        };

        match action {
            KeyAction::Press => {
                self.enigo.key(k, Press)?;
            }
            KeyAction::Release => {
                self.enigo.key(k, Release)?;
            }
        }
        Ok(())
    }
}
