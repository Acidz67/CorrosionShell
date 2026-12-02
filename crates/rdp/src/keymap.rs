//! Linux evdev key codes to RDP (PC/AT set 1) scan codes.
//!
//! Scan codes name physical keys, so the server applies its own keyboard
//! layout, as with a local keyboard. GTK reports X11/XKB key codes, which
//! are evdev codes plus 8 on both X11 and Wayland.

/// Scan code for an XKB key code, with bit `0xE000` set for extended keys.
pub fn scancode_from_xkb(keycode: u32) -> Option<u16> {
    scancode_from_evdev(keycode.checked_sub(8)?)
}

/// Scan code for an evdev key code (`KEY_*` in `linux/input-event-codes.h`).
pub fn scancode_from_evdev(code: u32) -> Option<u16> {
    const E: u16 = 0xE000;
    Some(match code {
        // ESC .. KP_DOT and F11/F12 match set 1 directly.
        1..=83 => code as u16,
        86 => 0x56,      // KEY_102ND (the extra key on ISO keyboards)
        87 => 0x57,      // F11
        88 => 0x58,      // F12
        89 => 0x73,      // KEY_RO (Japanese)
        92 => 0x79,      // KEY_HENKAN
        93 => 0x70,      // KEY_KATAKANAHIRAGANA
        94 => 0x7B,      // KEY_MUHENKAN
        96 => E | 0x1C,  // KP_ENTER
        97 => E | 0x1D,  // RIGHTCTRL
        98 => E | 0x35,  // KP_SLASH
        99 => E | 0x37,  // SYSRQ / Print Screen
        100 => E | 0x38, // RIGHTALT (AltGr)
        102 => E | 0x47, // HOME
        103 => E | 0x48, // UP
        104 => E | 0x49, // PAGEUP
        105 => E | 0x4B, // LEFT
        106 => E | 0x4D, // RIGHT
        107 => E | 0x4F, // END
        108 => E | 0x50, // DOWN
        109 => E | 0x51, // PAGEDOWN
        110 => E | 0x52, // INSERT
        111 => E | 0x53, // DELETE
        113 => E | 0x20, // MUTE
        114 => E | 0x2E, // VOLUMEDOWN
        115 => E | 0x30, // VOLUMEUP
        117 => 0x59,     // KP_EQUAL
        119 => E | 0x46, // PAUSE (as Ctrl+Break)
        121 => 0x7E,     // KP_COMMA
        124 => 0x7D,     // KEY_YEN
        125 => E | 0x5B, // LEFTMETA (Windows key)
        126 => E | 0x5C, // RIGHTMETA
        127 => E | 0x5D, // COMPOSE (Menu key)
        163 => E | 0x19, // NEXTSONG
        164 => E | 0x22, // PLAYPAUSE
        165 => E | 0x10, // PREVIOUSSONG
        166 => E | 0x24, // STOPCD
        183..=194 => 0x64 + (code - 183) as u16, // F13 .. F24
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_keys() {
        // XKB code 9 is Escape, 38 is A, 36 is Return.
        assert_eq!(scancode_from_xkb(9), Some(0x01));
        assert_eq!(scancode_from_xkb(38), Some(0x1E));
        assert_eq!(scancode_from_xkb(36), Some(0x1C));
        assert_eq!(scancode_from_evdev(103), Some(0xE048));
        assert_eq!(scancode_from_evdev(125), Some(0xE05B));
        assert_eq!(scancode_from_evdev(194), Some(0x6F));
        assert_eq!(scancode_from_xkb(3), None);
        assert_eq!(scancode_from_evdev(0), None);
    }
}
