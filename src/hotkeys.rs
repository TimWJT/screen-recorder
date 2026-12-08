//! Global hotkeys: registering them, naming them ("Ctrl+Shift+F9") and reading a new one
//! from a key press while the user rebinds.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyNameTextW, GetKeyState, MapVirtualKeyW, RegisterHotKey, UnregisterHotKey,
    HOT_KEY_MODIFIERS, MAPVK_VK_TO_VSC, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
    VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};

use crate::settings::Hotkey;

pub const HK_TOGGLE_RECORD: i32 = 1;
pub const HK_SAVE_REPLAY: i32 = 2;

/// Which hotkey the user is changing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyTarget {
    Record,
    Replay,
}

/// (Re-)register `id` as `hk`. An empty hotkey just unregisters. Returns whether Windows
/// accepted it (it fails when another app owns the combo).
pub fn register(hwnd: HWND, id: i32, hk: Hotkey) -> bool {
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), id);
        if hk.is_none() {
            return true;
        }
        RegisterHotKey(
            Some(hwnd),
            id,
            HOT_KEY_MODIFIERS(hk.modifiers) | MOD_NOREPEAT,
            hk.vk,
        )
        .is_ok()
    }
}

pub fn unregister(hwnd: HWND, id: i32) {
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), id);
    }
}

/// Lone modifier keys can't be a hotkey by themselves: keep waiting for the real key.
pub fn is_modifier_key(vk: u32) -> bool {
    const LEFT_RIGHT: [u32; 6] = [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5]; // L/R Shift, Ctrl, Alt
    vk == VK_SHIFT.0 as u32
        || vk == VK_CONTROL.0 as u32
        || vk == VK_MENU.0 as u32
        || vk == VK_LWIN.0 as u32
        || vk == VK_RWIN.0 as u32
        || LEFT_RIGHT.contains(&vk)
}

/// The hotkey for key `vk` with whichever modifiers are held down right now.
pub fn from_key_press(vk: u32) -> Hotkey {
    let down = |k: u16| unsafe { GetKeyState(k as i32) } < 0;
    let mut modifiers = 0;
    if down(VK_CONTROL.0) {
        modifiers |= MOD_CONTROL.0;
    }
    if down(VK_MENU.0) {
        modifiers |= MOD_ALT.0;
    }
    if down(VK_SHIFT.0) {
        modifiers |= MOD_SHIFT.0;
    }
    if down(VK_LWIN.0) || down(VK_RWIN.0) {
        modifiers |= MOD_WIN.0;
    }
    Hotkey { modifiers, vk }
}

/// "Ctrl+Shift+F9", or "None".
pub fn label(hk: Hotkey) -> String {
    if hk.is_none() {
        return "None".into();
    }
    let mut out = String::new();
    for (bit, name) in [
        (MOD_CONTROL.0, "Ctrl+"),
        (MOD_ALT.0, "Alt+"),
        (MOD_SHIFT.0, "Shift+"),
        (MOD_WIN.0, "Win+"),
    ] {
        if hk.modifiers & bit != 0 {
            out.push_str(name);
        }
    }
    out.push_str(&key_name(hk.vk));
    out
}

fn key_name(vk: u32) -> String {
    let fixed = match vk {
        0x70..=0x87 => return format!("F{}", vk - 0x70 + 1),
        0x30..=0x39 | 0x41..=0x5A => return char::from(vk as u8).to_string(),
        0x60..=0x69 => return format!("Num {}", vk - 0x60),
        0x20 => "Space",
        0x2D => "Insert",
        0x2E => "Delete",
        0x24 => "Home",
        0x23 => "End",
        0x21 => "PgUp",
        0x22 => "PgDn",
        0x25 => "Left",
        0x26 => "Up",
        0x27 => "Right",
        0x28 => "Down",
        0x2C => "PrtSc",
        0x13 => "Pause",
        0x91 => "Scroll Lock",
        0x09 => "Tab",
        0x0D => "Enter",
        _ => "",
    };
    if !fixed.is_empty() {
        return fixed.into();
    }
    // Punctuation etc.: ask Windows for the name on this keyboard layout.
    unsafe {
        let scan = MapVirtualKeyW(vk, MAPVK_VK_TO_VSC);
        let mut buf = [0u16; 32];
        let n = GetKeyNameTextW((scan << 16) as i32, &mut buf);
        if n > 0 {
            return String::from_utf16_lossy(&buf[..n as usize]);
        }
    }
    format!("Key {vk:#04X}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(label(Hotkey::F9), "F9");
        assert_eq!(label(Hotkey::NONE), "None");
        assert_eq!(
            label(Hotkey { modifiers: MOD_CONTROL.0 | MOD_SHIFT.0, vk: 0x52 }),
            "Ctrl+Shift+R"
        );
        assert_eq!(label(Hotkey { modifiers: MOD_ALT.0, vk: 0x7B }), "Alt+F12");
    }

    #[test]
    fn modifiers_alone_are_not_hotkeys() {
        assert!(is_modifier_key(VK_SHIFT.0 as u32));
        assert!(is_modifier_key(0xA2)); // left Ctrl
        assert!(!is_modifier_key(0x78)); // F9
    }
}
