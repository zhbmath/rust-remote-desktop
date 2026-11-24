use std::sync::mpsc;
use std::sync::Arc;

/// Captured frame data, shared across all platforms.
///
/// `data` is reference counted so the capture back-end can keep the last good
/// frame for retransmission (and share it with the encoder) without copying the
/// whole framebuffer on every captured frame.
#[derive(Clone, Debug)]
pub struct Frame {
    pub data: Arc<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    #[allow(dead_code)]
    pub timestamp: u64,
}

/// Platform-agnostic screen capture trait
pub trait Capture: Send + Sync {
    fn new() -> Self
    where
        Self: Sized;
    fn start(&self, tx: mpsc::SyncSender<Frame>) -> anyhow::Result<()>;
    fn stop(&self);

    /// Switch the captured display. Default no-op for platforms that don't support it.
    fn select_display(&self, _display_id: u32) -> anyhow::Result<()> {
        Ok(())
    }

    /// Enumerate available displays. Returns (id, width, height, is_primary).
    fn enumerate_displays(&self) -> Vec<(u32, u64, u64, bool)> {
        vec![]
    }
}

// Re-export platform-specific implementation
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "windows")]
pub use windows::DxgiCapture as PlatformCapture;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod pipewire;

// Linux: PipeWire is the preferred capture (DMA-BUF zero-copy).
// X11Capture is exported as fallback for systems without PipeWire/Portal.
#[cfg(target_os = "linux")]
pub use pipewire::PipeWireCapture as PlatformCapture;
#[cfg(target_os = "linux")]
pub use pipewire::PipeWireCapture;
#[cfg(target_os = "linux")]
pub use linux::X11Capture as X11FallbackCapture;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::CoreGraphicsCapture as PlatformCapture;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_frame_construction() {
        let data = vec![0u8; 1920 * 1080 * 4];
        let frame = Frame {
            data: Arc::new(data.clone()),
            width: 1920,
            height: 1080,
            timestamp: 12345,
        };
        assert_eq!(frame.width, 1920);
        assert_eq!(frame.height, 1080);
        assert_eq!(frame.timestamp, 12345);
        assert_eq!(frame.data.len(), data.len());
    }

    #[test]
    fn test_frame_clone() {
        let frame = Frame {
            data: Arc::new(vec![1, 2, 3, 4]),
            width: 2,
            height: 2,
            timestamp: 100,
        };
        let cloned = frame.clone();
        assert_eq!(cloned.width, frame.width);
        assert_eq!(cloned.height, frame.height);
        assert_eq!(cloned.timestamp, frame.timestamp);
        assert_eq!(cloned.data, frame.data);
    }

    #[test]
    fn test_frame_debug_format() {
        let frame = Frame {
            data: Arc::new(vec![0u8; 16]),
            width: 4,
            height: 4,
            timestamp: 0,
        };
        let debug = format!("{:?}", frame);
        assert!(debug.contains("Frame"));
        assert!(debug.contains("width"));
    }

    /// A mock Capture implementation that only overrides required methods.
    struct MockCapture;

    impl Capture for MockCapture {
        fn new() -> Self {
            MockCapture
        }
        fn start(&self, _tx: mpsc::SyncSender<Frame>) -> anyhow::Result<()> {
            Ok(())
        }
        fn stop(&self) {}
    }

    #[test]
    fn test_capture_default_select_display_succeeds() {
        let cap = MockCapture::new();
        // Default implementation is a no-op that returns Ok
        assert!(cap.select_display(1).is_ok());
        assert!(cap.select_display(999).is_ok());
    }

    #[test]
    fn test_capture_default_enumerate_displays_empty() {
        let cap = MockCapture::new();
        // Default implementation returns an empty vector
        let displays = cap.enumerate_displays();
        assert!(displays.is_empty());
    }
}
