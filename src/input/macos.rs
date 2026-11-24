//! macOS input simulation using `enigo`.
//!
//! Screen size is obtained dynamically via `NSScreen` (Objective-C runtime)
//! so that mouse coordinate mapping works correctly on all display sizes
//! and respects Retina backing scale.

use enigo::{Enigo, Key, KeyboardControllable, MouseButton, MouseControllable};
use objc::{class, msg_send, runtime::Object, sel, sel_impl};
use objc_id::Id;

pub struct InputHandler {
    enigo: Enigo,
    width: u32,
    height: u32,
}

/// Get the main screen's logical size using NSScreen.
/// Returns (width, height) in points, not pixels.
fn main_screen_size() -> (u32, u32) {
    unsafe {
        let cls = class!(NSScreen);
        let screen: *mut Object = msg_send![cls, mainScreen];
        if screen.is_null() {
            return (1920, 1080);
        }
        let frame: CGRect = msg_send![screen, frame];
        let w = frame.size.width as u32;
        let h = frame.size.height as u32;
        if w == 0 || h == 0 {
            (1920, 1080)
        } else {
            (w, h)
        }
    }
}

#[repr(C)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[repr(C)]
struct CGPoint {
    x: f64,
    y: f64,
}

impl InputHandler {
    pub fn new() -> Self {
        let (width, height) = main_screen_size();
        log!("[input] macOS screen size: {}x{}", width, height);
        InputHandler {
            enigo: Enigo::new(),
            width,
            height,
        }
    }

    pub fn mouse_move(&mut self, x: i32, y: i32) {
        self.enigo.mouse_move_to(x, y);
    }

    pub fn mouse_down(&mut self, button: u8) {
        let btn = match button {
            0 => MouseButton::Left,
            1 => MouseButton::Right,
            2 => MouseButton::Middle,
            _ => MouseButton::Left,
        };
        self.enigo.mouse_down(btn);
    }

    pub fn mouse_up(&mut self, button: u8) {
        let btn = match button {
            0 => MouseButton::Left,
            1 => MouseButton::Right,
            2 => MouseButton::Middle,
            _ => MouseButton::Left,
        };
        self.enigo.mouse_up(btn);
    }

    pub fn mouse_scroll(&mut self, dx: i32, dy: i32) {
        self.enigo.mouse_scroll_x(dx);
        self.enigo.mouse_scroll_y(dy);
    }

    pub fn key_down(&mut self, key: u32) {
        self.enigo.key_down(Key::Layout(key as u16));
    }

    pub fn key_up(&mut self, key: u32) {
        self.enigo.key_up(Key::Layout(key as u16));
    }

    pub fn screen_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}
