//! GPUI key names to PC scan codes, set 1, which guests receive through the PS/2 keyboard.
//!
//! Keys are matched by the character they type, so the guest must use the same keyboard
//! layout as the host for symbols to come out right.

/// A key's make code; extended keys (arrows, navigation) are sent after 0xE0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanCode {
    pub code: u8,
    pub extended: bool,
}

impl ScanCode {
    pub const fn plain(code: u8) -> Self {
        Self {
            code,
            extended: false,
        }
    }

    const fn extended(code: u8) -> Self {
        Self {
            code,
            extended: true,
        }
    }

    /// The bytes for pressing (`make`) or releasing the key.
    pub fn bytes(self, pressed: bool) -> Vec<u8> {
        let code = if pressed { self.code } else { self.code | 0x80 };
        if self.extended {
            vec![0xE0, code]
        } else {
            vec![code]
        }
    }
}

pub const LEFT_CONTROL: ScanCode = ScanCode::plain(0x1D);
pub const LEFT_SHIFT: ScanCode = ScanCode::plain(0x2A);
pub const LEFT_ALT: ScanCode = ScanCode::plain(0x38);
pub const DELETE: ScanCode = ScanCode::extended(0x53);

/// Digits and symbols of a US keyboard: unshifted, shifted, and their key.
const SYMBOLS: [(char, char, u8); 21] = [
    ('1', '!', 0x02),
    ('2', '@', 0x03),
    ('3', '#', 0x04),
    ('4', '$', 0x05),
    ('5', '%', 0x06),
    ('6', '^', 0x07),
    ('7', '&', 0x08),
    ('8', '*', 0x09),
    ('9', '(', 0x0A),
    ('0', ')', 0x0B),
    ('-', '_', 0x0C),
    ('=', '+', 0x0D),
    ('[', '{', 0x1A),
    (']', '}', 0x1B),
    (';', ':', 0x27),
    ('\'', '"', 0x28),
    ('`', '~', 0x29),
    ('\\', '|', 0x2B),
    (',', '<', 0x33),
    ('.', '>', 0x34),
    ('/', '?', 0x35),
];

/// A digit or symbol as one character: its key on a US keyboard and whether it takes
/// Shift there. The guest gets the character the host typed, whatever host keys made it.
pub fn symbol(key: &str) -> Option<(ScanCode, bool)> {
    let mut chars = key.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return None;
    };
    if c == ' ' {
        return Some((ScanCode::plain(0x39), false));
    }
    SYMBOLS.iter().find_map(|&(plain, shifted, code)| {
        (c == plain || c == shifted).then_some((ScanCode::plain(code), c == shifted))
    })
}

/// The scan code of a GPUI key name, shifted symbols included.
pub fn scan_code(key: &str) -> Option<ScanCode> {
    const LETTERS: &[u8; 26] = &[
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, // a-m
        0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C, // n-z
    ];
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let lower = c.to_ascii_lowercase();
        if lower.is_ascii_lowercase() {
            return Some(ScanCode::plain(LETTERS[(lower as u8 - b'a') as usize]));
        }
        return symbol(key).map(|(code, _)| code);
    }
    let code = match key {
        "escape" => ScanCode::plain(0x01),
        "backspace" => ScanCode::plain(0x0E),
        "tab" => ScanCode::plain(0x0F),
        "enter" => ScanCode::plain(0x1C),
        "space" => ScanCode::plain(0x39),
        "capslock" => ScanCode::plain(0x3A),
        "f11" => ScanCode::plain(0x57),
        "f12" => ScanCode::plain(0x58),
        "home" => ScanCode::extended(0x47),
        "up" => ScanCode::extended(0x48),
        "pageup" => ScanCode::extended(0x49),
        "left" => ScanCode::extended(0x4B),
        "right" => ScanCode::extended(0x4D),
        "end" => ScanCode::extended(0x4F),
        "down" => ScanCode::extended(0x50),
        "pagedown" => ScanCode::extended(0x51),
        "insert" => ScanCode::extended(0x52),
        "delete" => DELETE,
        function => {
            // F1-F10 are 0x3B-0x44.
            let number: u8 = function.strip_prefix('f')?.parse().ok()?;
            if !(1..=10).contains(&number) {
                return None;
            }
            ScanCode::plain(0x3A + number)
        }
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_digits_and_symbols() {
        assert_eq!(scan_code("a"), Some(ScanCode::plain(0x1E)));
        assert_eq!(scan_code("Z"), Some(ScanCode::plain(0x2C)));
        assert_eq!(scan_code("0"), Some(ScanCode::plain(0x0B)));
        assert_eq!(scan_code("?"), Some(ScanCode::plain(0x35)));
        assert_eq!(scan_code("é"), None);
    }

    #[test]
    fn symbols_know_their_shift() {
        assert_eq!(symbol("/"), Some((ScanCode::plain(0x35), false)));
        assert_eq!(symbol("?"), Some((ScanCode::plain(0x35), true)));
        assert_eq!(symbol("|"), Some((ScanCode::plain(0x2B), true)));
        assert_eq!(symbol("a"), None);
    }

    #[test]
    fn named_and_function_keys() {
        assert_eq!(scan_code("escape"), Some(ScanCode::plain(0x01)));
        assert_eq!(scan_code("f1"), Some(ScanCode::plain(0x3B)));
        assert_eq!(scan_code("f10"), Some(ScanCode::plain(0x44)));
        assert_eq!(scan_code("f12"), Some(ScanCode::plain(0x58)));
        assert_eq!(scan_code("f13"), None);
    }

    #[test]
    fn extended_keys_send_a_prefix() {
        assert_eq!(scan_code("down").unwrap().bytes(true), [0xE0, 0x50]);
        assert_eq!(scan_code("down").unwrap().bytes(false), [0xE0, 0xD0]);
        assert_eq!(scan_code("enter").unwrap().bytes(false), [0x9C]);
    }
}
