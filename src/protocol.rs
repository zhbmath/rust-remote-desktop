use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type")]
pub enum ClientMessage {
    #[serde(rename = "mouse_move")]
    MouseMove { x: i32, y: i32 },
    #[serde(rename = "mouse_click")]
    MouseClick {
        button: MouseButton,
        x: i32,
        y: i32,
        action: ClickAction,
    },
    #[serde(rename = "mouse_scroll")]
    MouseScroll { x: i32, y: i32, delta: i32 },
    #[serde(rename = "key")]
    Key { key: String, action: KeyAction },
    #[serde(rename = "resize")]
    Resize { width: u32, height: u32 },
    #[serde(rename = "clipboard")]
    Clipboard { text: String },
    /// Keepalive from the page; no side effect. Without this variant the 5s
    /// heartbeat failed to deserialize and produced a warning every 5s.
    #[serde(rename = "ping")]
    Ping,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum MouseButton {
    #[serde(rename = "left")]
    Left,
    #[serde(rename = "right")]
    Right,
    #[serde(rename = "middle")]
    Middle,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum ClickAction {
    #[serde(rename = "press")]
    Press,
    #[serde(rename = "release")]
    Release,
    #[serde(rename = "click")]
    Click,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum KeyAction {
    #[serde(rename = "press")]
    Press,
    #[serde(rename = "release")]
    Release,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(msg: &ClientMessage) -> ClientMessage {
        let json = serde_json::to_string(msg).unwrap();
        serde_json::from_str(&json).expect("round-trip deserialize failed")
    }

    #[test]
    fn test_mouse_move_roundtrip() {
        let msg = ClientMessage::MouseMove { x: 100, y: 200 };
        let back = roundtrip(&msg);
        match back {
            ClientMessage::MouseMove { x, y } => {
                assert_eq!(x, 100);
                assert_eq!(y, 200);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_mouse_click_roundtrip() {
        let msg = ClientMessage::MouseClick {
            button: MouseButton::Right,
            x: 50,
            y: 60,
            action: ClickAction::Click,
        };
        let back = roundtrip(&msg);
        match back {
            ClientMessage::MouseClick { button, x, y, action } => {
                assert!(matches!(button, MouseButton::Right));
                assert_eq!(x, 50);
                assert_eq!(y, 60);
                assert!(matches!(action, ClickAction::Click));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_mouse_scroll_roundtrip() {
        let msg = ClientMessage::MouseScroll { x: 0, y: 0, delta: -3 };
        let back = roundtrip(&msg);
        match back {
            ClientMessage::MouseScroll { delta, .. } => assert_eq!(delta, -3),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_key_roundtrip() {
        let msg = ClientMessage::Key {
            key: "a".to_string(),
            action: KeyAction::Press,
        };
        let back = roundtrip(&msg);
        match back {
            ClientMessage::Key { key, action } => {
                assert_eq!(key, "a");
                assert!(matches!(action, KeyAction::Press));
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_resize_roundtrip() {
        let msg = ClientMessage::Resize { width: 1920, height: 1080 };
        let back = roundtrip(&msg);
        match back {
            ClientMessage::Resize { width, height } => {
                assert_eq!(width, 1920);
                assert_eq!(height, 1080);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_clipboard_roundtrip() {
        let msg = ClientMessage::Clipboard {
            text: "hello world".to_string(),
        };
        let back = roundtrip(&msg);
        match back {
            ClientMessage::Clipboard { text } => assert_eq!(text, "hello world"),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_clipboard_unicode() {
        let msg = ClientMessage::Clipboard {
            text: "你好，世界 🌍".to_string(),
        };
        let back = roundtrip(&msg);
        match back {
            ClientMessage::Clipboard { text } => assert_eq!(text, "你好，世界 🌍"),
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn test_mouse_button_serialization() {
        for (b, name) in [
            (MouseButton::Left, "left"),
            (MouseButton::Right, "right"),
            (MouseButton::Middle, "middle"),
        ] {
            let json = serde_json::to_string(&b).unwrap();
            assert_eq!(json, format!("\"{}\"", name));
        }
    }

    #[test]
    fn test_invalid_message_deserializes_to_error() {
        // Missing type field should fail
        let result: Result<ClientMessage, _> = serde_json::from_str(r#"{"x":1,"y":2}"#);
        assert!(result.is_err());
    }
}
