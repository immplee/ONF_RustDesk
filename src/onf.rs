//! What the ONF build adds to RustDesk. Upstream files only call into this one.
//! The macOS app can only start connections; the Windows app can only accept them.

use base::config::keys;
use hbb_common::config;

const CONN_TYPE: &str = if cfg!(target_os = "macos") {
    "outgoing"
} else {
    "incoming"
};

/// Mouse event type for "the pointer left the Mac window with the button down".
/// Upstream uses 0-5 and ignores the rest, so an official peer does nothing.
pub const MOUSE_TYPE_DRAG_OUT: i32 = 6;

/// How many times copied files have been announced to the peer.
/// A drop waits for this before it pastes.
#[cfg(target_os = "macos")]
pub static FILES_ANNOUNCED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

pub fn apply_defaults() {
    config::HARD_SETTINGS
        .write()
        .unwrap()
        .insert("conn-type".to_owned(), CONN_TYPE.to_owned());
    // An official update would replace this build.
    config::OVERWRITE_LOCAL_SETTINGS
        .write()
        .unwrap()
        .insert(keys::OPTION_ENABLE_CHECK_UPDATE.to_owned(), "N".to_owned());
    config::OVERWRITE_SETTINGS
        .write()
        .unwrap()
        .insert(keys::OPTION_ALLOW_AUTO_UPDATE.to_owned(), "N".to_owned());
    #[cfg(target_os = "macos")]
    config::DEFAULT_DISPLAY_SETTINGS
        .write()
        .unwrap()
        .insert("allow_swap_key".to_owned(), "Y".to_owned());
    // Nothing can connect to this app, so switching sides would only end the session.
    #[cfg(target_os = "macos")]
    config::BUILTIN_SETTINGS.write().unwrap().insert(
        keys::OPTION_HIDE_TOOLBAR_SWITCH_SIDES.to_owned(),
        "Y".to_owned(),
    );
}

/// The window the left button last went down on, where a file drag would come from.
#[cfg(windows)]
static PRESSED_WINDOW: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(windows)]
pub fn remember_pressed_window() {
    use winapi::um::winuser::{GetAncestor, GetCursorPos, WindowFromPoint, GA_ROOT};
    let window = unsafe {
        let mut point = std::mem::zeroed();
        GetCursorPos(&mut point);
        GetAncestor(WindowFromPoint(point), GA_ROOT)
    };
    PRESSED_WINDOW.store(window as usize, std::sync::atomic::Ordering::SeqCst);
}

/// If a file is being dragged, brings the window it comes from to the front, so that the keys
/// sent next reach that window. False means that no keys may be sent.
#[cfg(windows)]
pub fn raise_drag_source() -> bool {
    use winapi::um::winuser::{
        GetClassNameA, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId,
        SetForegroundWindow, GUITHREADINFO,
    };
    let window = PRESSED_WINDOW.load(std::sync::atomic::Ordering::SeqCst) as _;
    unsafe {
        let thread = GetWindowThreadProcessId(window, std::ptr::null_mut());
        let mut info: GUITHREADINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<GUITHREADINFO>() as _;
        if thread == 0 || GetGUIThreadInfo(thread, &mut info) == 0 {
            return false;
        }
        // OLE drag and drop captures the mouse with a window of this class. Selecting text,
        // moving a window and rubber-band selection capture it with their own window.
        let mut class = [0u8; 32];
        let len = GetClassNameA(info.hwndCapture, class.as_mut_ptr() as _, class.len() as _);
        if &class[..len as usize] != b"CLIPBRDWNDCLASS" {
            return false;
        }
        SetForegroundWindow(window);
        std::thread::sleep(std::time::Duration::from_millis(100));
        GetForegroundWindow() == window
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use base::message_proto::{ControlKey, KeyEvent, KeyboardMode};
    use rdev::{Event, EventType};
    use std::sync::Mutex;

    const COMMAND_LEFT: u32 = 55;
    const COMMAND_RIGHT: u32 = 54;
    const OPTION_LEFT: u32 = 58;
    const TAB: u32 = 48;

    /// Command is sent as Ctrl, so Command+Tab would arrive as Ctrl+Tab.
    /// This turns it into Alt+Tab and keeps Alt down until Command is released.
    pub(super) struct CmdTab {
        command: Option<u32>,
        switching: bool,
    }

    impl CmdTab {
        pub(super) const fn new() -> Self {
            Self {
                command: None,
                switching: false,
            }
        }

        /// The (macOS key code, down) pairs to send in place of this one.
        pub(super) fn map(&mut self, code: u32, down: bool) -> Vec<(u32, bool)> {
            match (code, down, self.command) {
                (COMMAND_LEFT | COMMAND_RIGHT, true, _) => {
                    self.command = Some(code);
                    // The release may have gone to another window.
                    self.switching = false;
                }
                (COMMAND_LEFT | COMMAND_RIGHT, false, _) => {
                    self.command = None;
                    if std::mem::take(&mut self.switching) {
                        return vec![(OPTION_LEFT, false)];
                    }
                }
                (TAB, true, Some(command)) if !self.switching => {
                    self.switching = true;
                    return vec![(command, false), (OPTION_LEFT, true), (TAB, true)];
                }
                _ => {}
            }
            vec![(code, down)]
        }
    }

    static CMD_TAB: Mutex<CmdTab> = Mutex::new(CmdTab::new());

    pub fn map_keys(peer: &str, event: &Event) -> Vec<Event> {
        let down = match event.event_type {
            EventType::KeyPress(_) => true,
            EventType::KeyRelease(_) => false,
            _ => return vec![event.clone()],
        };
        if peer != "windows" {
            return vec![event.clone()];
        }
        CMD_TAB
            .lock()
            .unwrap()
            .map(event.platform_code, down)
            .into_iter()
            .map(|(code, down)| {
                if code == event.platform_code {
                    return event.clone();
                }
                let key = rdev::macos_key_from_code(code as _);
                Event {
                    event_type: if down {
                        EventType::KeyPress(key)
                    } else {
                        EventType::KeyRelease(key)
                    },
                    platform_code: code,
                    ..event.clone()
                }
            })
            .collect()
    }

    /// Called by the macOS runner when the user switches between Korean and English.
    #[no_mangle]
    pub extern "C" fn onf_input_source_changed() {
        if !crate::keyboard::is_keyboard_hooked()
            || crate::keyboard::get_peer_platform().to_lowercase() != "windows"
        {
            return;
        }
        let mut key_event = KeyEvent::new();
        key_event.mode = KeyboardMode::Legacy.into();
        key_event.press = true;
        key_event.set_control_key(ControlKey::Hangul);
        crate::keyboard::send_key_event(&key_event);
    }
}
#[cfg(target_os = "macos")]
pub use mac::map_keys;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn onf_direction_is_fixed() {
        apply_defaults();
        assert_eq!(config::is_outgoing_only(), cfg!(target_os = "macos"));
        assert_eq!(config::is_incoming_only(), !cfg!(target_os = "macos"));
    }

    #[test]
    fn onf_auto_update_cannot_be_turned_on() {
        apply_defaults();
        let key = keys::OPTION_ALLOW_AUTO_UPDATE;
        config::Config::set_option(key.to_owned(), "Y".to_owned());
        assert!(!config::Config::get_bool_option(key));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn onf_command_tab_becomes_alt_tab() {
        let (cmd, opt, tab, c) = (55, 58, 48, 8);
        let mut keys = mac::CmdTab::new();
        assert_eq!(keys.map(cmd, true), [(cmd, true)]);
        assert_eq!(keys.map(tab, true), [(cmd, false), (opt, true), (tab, true)]);
        assert_eq!(keys.map(tab, false), [(tab, false)]);
        assert_eq!(keys.map(tab, true), [(tab, true)]);
        assert_eq!(keys.map(cmd, false), [(opt, false)]);

        // Other shortcuts and a plain Tab stay as they are.
        assert_eq!(keys.map(tab, true), [(tab, true)]);
        assert_eq!(keys.map(cmd, true), [(cmd, true)]);
        assert_eq!(keys.map(c, true), [(c, true)]);
        assert_eq!(keys.map(cmd, false), [(cmd, false)]);

        // Command released in another window: the next Command must not end as Alt.
        keys.map(cmd, true);
        keys.map(tab, true);
        assert_eq!(keys.map(cmd, true), [(cmd, true)]);
        assert_eq!(keys.map(cmd, false), [(cmd, false)]);
    }
}
