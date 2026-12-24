//! GTK's keys, modifiers and cursors in Chromium's terms.

use webkit6::{gdk, gdk::Key, glib::translate::IntoGlib};

/// Chromium's event flags for GTK's modifiers.
pub fn flags(state: gdk::ModifierType) -> u32 {
    use gdk::ModifierType as M;
    [
        (M::LOCK_MASK, 1),
        (M::SHIFT_MASK, 2),
        (M::CONTROL_MASK, 4),
        (M::ALT_MASK, 8),
        (M::BUTTON1_MASK, 16),
        (M::BUTTON2_MASK, 32),
        (M::BUTTON3_MASK, 64),
        (M::SUPER_MASK, 128),
        (M::META_MASK, 128),
    ]
    .into_iter()
    .filter(|(m, _)| state.contains(*m))
    .fold(0, |flags, (_, f)| flags | f)
}

/// Flags for the key itself: on the keypad, or the left or right one of a
/// pair.
pub fn key_flags(key: Key) -> u32 {
    const KEY_PAD: u32 = 512;
    const LEFT: u32 = 1024;
    const RIGHT: u32 = 2048;
    let name = key.name().map(|n| n.to_string()).unwrap_or_default();
    if name.starts_with("KP_") {
        KEY_PAD
    } else if name.ends_with("_L") {
        LEFT
    } else if name.ends_with("_R") {
        RIGHT
    } else {
        0
    }
}

/// The Windows virtual key code Chromium wants for a key: `base` is the
/// key without modifiers in the current layout, `keycode` the hardware
/// one, for the digit row of layouts where it types other characters.
pub fn windows_key_code(base: Key, keycode: u32) -> i32 {
    match base {
        Key::BackSpace => 0x08,
        Key::Tab | Key::ISO_Left_Tab => 0x09,
        Key::Clear | Key::KP_Begin => 0x0c,
        Key::Return | Key::KP_Enter | Key::ISO_Enter => 0x0d,
        Key::Shift_L | Key::Shift_R => 0x10,
        Key::Control_L | Key::Control_R => 0x11,
        Key::Alt_L | Key::Alt_R | Key::Meta_L | Key::Meta_R => 0x12,
        Key::ISO_Level3_Shift => 0xa5,
        Key::Pause => 0x13,
        Key::Caps_Lock => 0x14,
        Key::Escape => 0x1b,
        Key::space => 0x20,
        Key::Page_Up | Key::KP_Page_Up => 0x21,
        Key::Page_Down | Key::KP_Page_Down => 0x22,
        Key::End | Key::KP_End => 0x23,
        Key::Home | Key::KP_Home => 0x24,
        Key::Left | Key::KP_Left => 0x25,
        Key::Up | Key::KP_Up => 0x26,
        Key::Right | Key::KP_Right => 0x27,
        Key::Down | Key::KP_Down => 0x28,
        Key::Print => 0x2c,
        Key::Insert | Key::KP_Insert => 0x2d,
        Key::Delete | Key::KP_Delete => 0x2e,
        Key::Super_L => 0x5b,
        Key::Super_R => 0x5c,
        Key::Menu => 0x5d,
        Key::KP_0 => 0x60,
        Key::KP_1 => 0x61,
        Key::KP_2 => 0x62,
        Key::KP_3 => 0x63,
        Key::KP_4 => 0x64,
        Key::KP_5 => 0x65,
        Key::KP_6 => 0x66,
        Key::KP_7 => 0x67,
        Key::KP_8 => 0x68,
        Key::KP_9 => 0x69,
        Key::KP_Multiply => 0x6a,
        Key::KP_Add => 0x6b,
        Key::KP_Separator => 0x6c,
        Key::KP_Subtract => 0x6d,
        Key::KP_Decimal => 0x6e,
        Key::KP_Divide => 0x6f,
        Key::Num_Lock => 0x90,
        Key::Scroll_Lock => 0x91,
        Key::semicolon | Key::colon => 0xba,
        Key::equal | Key::plus => 0xbb,
        Key::comma | Key::less => 0xbc,
        Key::minus | Key::underscore => 0xbd,
        Key::period | Key::greater => 0xbe,
        Key::slash | Key::question => 0xbf,
        Key::grave | Key::asciitilde | Key::dead_grave => 0xc0,
        Key::bracketleft | Key::braceleft => 0xdb,
        Key::backslash | Key::bar => 0xdc,
        Key::bracketright | Key::braceright => 0xdd,
        Key::apostrophe | Key::quotedbl => 0xde,
        Key::AudioMute => 0xad,
        Key::AudioLowerVolume => 0xae,
        Key::AudioRaiseVolume => 0xaf,
        Key::AudioNext => 0xb0,
        Key::AudioPrev => 0xb1,
        Key::AudioStop => 0xb2,
        Key::AudioPlay | Key::AudioPause => 0xb3,
        Key::Back => 0xa6,
        Key::Forward => 0xa7,
        _ => other_key_code(base, keycode),
    }
}

/// Letters, digits, function keys, and keys only some layouts have.
fn other_key_code(base: Key, keycode: u32) -> i32 {
    if let Some(c) = base.to_unicode() {
        if c.is_ascii_alphabetic() {
            return c.to_ascii_uppercase() as i32;
        }
        if c.is_ascii_digit() {
            return c as i32;
        }
    }
    // The digit row, as X keycodes: 1 to 9, then 0.
    match keycode {
        10..=18 => return (b'1' + (keycode - 10) as u8) as i32,
        19 => return b'0' as i32,
        _ => {}
    }
    // F1 to F24.
    let f = base.into_glib();
    let f1 = Key::F1.into_glib();
    if (f1..f1 + 24).contains(&f) {
        return 0x70 + (f - f1) as i32;
    }
    // The key ISO keyboards have between Shift and Z, and else none.
    if keycode == 94 { 0xe2 } else { 0 }
}

/// The CSS name GTK knows for a Chromium cursor type, by its number in
/// `cef_cursor_type_t`.
pub fn cursor_name(kind: u32) -> &'static str {
    const NAMES: [&str; 50] = [
        "default",      // pointer
        "crosshair",    // cross
        "pointer",      // hand
        "text",         // I-beam
        "wait",
        "help",
        "e-resize",
        "n-resize",
        "ne-resize",
        "nw-resize",
        "s-resize",
        "se-resize",
        "sw-resize",
        "w-resize",
        "ns-resize",
        "ew-resize",
        "nesw-resize",
        "nwse-resize",
        "col-resize",
        "row-resize",
        "all-scroll", // middle panning
        "e-resize",   // east panning
        "n-resize",
        "ne-resize",
        "nw-resize",
        "s-resize",
        "se-resize",
        "sw-resize",
        "w-resize",
        "move",
        "vertical-text",
        "cell",
        "context-menu",
        "alias",
        "progress",
        "no-drop",
        "copy",
        "none",
        "not-allowed",
        "zoom-in",
        "zoom-out",
        "grab",
        "grabbing",
        "ns-resize", // middle panning, vertical
        "ew-resize", // middle panning, horizontal
        "default",   // custom, drawn by the page
        "default",   // drag and drop: none
        "move",
        "copy",
        "alias",
    ];
    NAMES.get(kind as usize).copied().unwrap_or("default")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_codes() {
        assert_eq!(windows_key_code(Key::a, 38), 0x41);
        assert_eq!(windows_key_code(Key::Z, 52), 0x5a);
        // `&` on the digit row of an AZERTY layout is still 1.
        assert_eq!(windows_key_code(Key::ampersand, 10), 0x31);
        assert_eq!(windows_key_code(Key::Return, 36), 0x0d);
        assert_eq!(windows_key_code(Key::F5, 71), 0x74);
        assert_eq!(windows_key_code(Key::KP_7, 79), 0x67);
    }

    #[test]
    fn modifier_flags() {
        let state = gdk::ModifierType::SHIFT_MASK | gdk::ModifierType::CONTROL_MASK;
        assert_eq!(flags(state), 6);
        assert_eq!(key_flags(Key::Shift_R), 2048);
    }
}
