/// Linux: use XRandR to get screen size (logical pixels)
pub fn get_logical_screen_size() -> (u32, u32) {
    // Try to get screen size from XCB connection
    if let Ok((conn, screen_num)) = xcb::Connection::connect(None) {
        let setup = conn.get_setup();
        if let Some(screen) = setup.roots().nth(screen_num as usize) {
            let w = screen.width_in_pixels();
            let h = screen.height_in_pixels();
            if w > 0 && h > 0 {
                log!("[input/linux] X11 screen size: {}x{}", w, h);
                return (w as u32, h as u32);
            }
        }
    }

    // Fallback: assume 1920x1080
    log!("[input/linux] failed to detect screen size, using 1920x1080");
    (1920, 1080)
}
