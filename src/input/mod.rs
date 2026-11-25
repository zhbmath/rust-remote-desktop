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
use windows::get_logical_screen_size;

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
                log!(
                    "[input] click {} {:?} at ({}, {})",
                    button_label(button),
                    action,
                    x,
                    y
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
            }
            ClientMessage::MouseClick {
                button,
                x,
                y,
                action,
            } => {
                let (sx, sy) = self.map_coords(x, y);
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
        }
        Ok(())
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
