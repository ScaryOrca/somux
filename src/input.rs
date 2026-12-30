//! Incremental key decoder used for the prefix key and for overlay input.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEvent {
    /// SGR mouse button code (includes modifier, motion and wheel bits).
    pub button: u8,
    /// 1-based cell coordinates.
    pub x: u16,
    pub y: u16,
    /// True for press (final `M`), false for release (final `m`).
    pub press: bool,
}

impl MouseEvent {
    pub fn is_wheel_up(&self) -> bool {
        self.press && (self.button & 64) != 0 && (self.button & 3) == 0
    }

    pub fn is_wheel_down(&self) -> bool {
        self.press && (self.button & 64) != 0 && (self.button & 3) == 1
    }

    pub fn is_wheel(&self) -> bool {
        self.is_wheel_up() || self.is_wheel_down()
    }

    pub fn is_motion(&self) -> bool {
        self.button & 32 != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Ctrl(u8),
    Enter,
    Tab,
    Backspace,
    Esc,
    Arrow(Direction, Modifiers),
    PageUp,
    PageDown,
    Home,
    End,
    Mouse(MouseEvent),
    Unknown,
}

pub enum Decoded {
    Key { key: Key, consumed: usize },
    Incomplete,
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >> 5 == 0b110 {
        2
    } else if first >> 4 == 0b1110 {
        3
    } else if first >> 3 == 0b11110 {
        4
    } else {
        0
    }
}

fn modifiers_from_param(param: u16) -> Modifiers {
    let bits = param.saturating_sub(1);
    Modifiers {
        shift: bits & 1 != 0,
        alt: bits & 2 != 0,
        ctrl: bits & 4 != 0,
    }
}

fn decode_csi(params: &[u8], final_byte: u8) -> Key {
    let param_str = std::str::from_utf8(params).unwrap_or("");
    let nums: Vec<u16> = param_str
        .split(';')
        .map(|p| p.parse::<u16>().unwrap_or(0))
        .collect();
    let modifier = nums.get(1).copied().unwrap_or(1);
    let mods = modifiers_from_param(modifier);
    match final_byte {
        b'A' => Key::Arrow(Direction::Up, mods),
        b'B' => Key::Arrow(Direction::Down, mods),
        b'C' => Key::Arrow(Direction::Right, mods),
        b'D' => Key::Arrow(Direction::Left, mods),
        b'H' => Key::Home,
        b'F' => Key::End,
        b'~' => match nums.first().copied().unwrap_or(0) {
            1 | 7 => Key::Home,
            4 | 8 => Key::End,
            5 => Key::PageUp,
            6 => Key::PageDown,
            _ => Key::Unknown,
        },
        _ => Key::Unknown,
    }
}

fn decode_sgr_mouse(params: &[u8], final_byte: u8) -> Option<Key> {
    if final_byte != b'M' && final_byte != b'm' {
        return None;
    }
    let rest = params.strip_prefix(b"<")?;
    let mut parts = rest.split(|&b| b == b';');
    let button = std::str::from_utf8(parts.next()?)
        .ok()?
        .parse::<u16>()
        .ok()?;
    let x = std::str::from_utf8(parts.next()?)
        .ok()?
        .parse::<u16>()
        .ok()?;
    let y = std::str::from_utf8(parts.next()?)
        .ok()?
        .parse::<u16>()
        .ok()?;
    if parts.next().is_some() || button > u8::MAX as u16 {
        return None;
    }
    Some(Key::Mouse(MouseEvent {
        button: button as u8,
        x,
        y,
        press: final_byte == b'M',
    }))
}

/// Tries to decode one key from the front of `buf`.
pub fn decode_key(buf: &[u8]) -> Decoded {
    let Some(&b0) = buf.first() else {
        return Decoded::Incomplete;
    };
    if b0 == 0x1b {
        if buf.len() == 1 {
            return Decoded::Incomplete;
        }
        match buf[1] {
            b'[' => {
                // CSI: parameter bytes 0x30..=0x3f, intermediates 0x20..=0x2f,
                // final byte 0x40..=0x7e.
                let mut i = 2;
                while i < buf.len() && !(0x40..=0x7e).contains(&buf[i]) {
                    if i > 64 {
                        return Decoded::Key {
                            key: Key::Unknown,
                            consumed: i,
                        };
                    }
                    i += 1;
                }
                if i >= buf.len() {
                    return Decoded::Incomplete;
                }
                let params = &buf[2..i];
                // Ignore any intermediate bytes (rare for keys we handle).
                let params: &[u8] = match params.iter().position(|&b| b < 0x30) {
                    Some(pos) => &params[..pos],
                    None => params,
                };
                let key = if params.first() == Some(&b'<') {
                    decode_sgr_mouse(params, buf[i]).unwrap_or(Key::Unknown)
                } else {
                    decode_csi(params, buf[i])
                };
                Decoded::Key {
                    key,
                    consumed: i + 1,
                }
            }
            b'O' => {
                if buf.len() < 3 {
                    return Decoded::Incomplete;
                }
                let key = match buf[2] {
                    b'A' => Key::Arrow(Direction::Up, Modifiers::default()),
                    b'B' => Key::Arrow(Direction::Down, Modifiers::default()),
                    b'C' => Key::Arrow(Direction::Right, Modifiers::default()),
                    b'D' => Key::Arrow(Direction::Left, Modifiers::default()),
                    b'H' => Key::Home,
                    b'F' => Key::End,
                    _ => Key::Unknown,
                };
                Decoded::Key { key, consumed: 3 }
            }
            _ => {
                // Alt+key: consume ESC plus one character.
                let len = utf8_len(buf[1]);
                if len == 0 {
                    return Decoded::Key {
                        key: Key::Unknown,
                        consumed: 2,
                    };
                }
                let need = 1 + len;
                if buf.len() < need {
                    return Decoded::Incomplete;
                }
                Decoded::Key {
                    key: Key::Unknown,
                    consumed: need,
                }
            }
        }
    } else if b0 == b'\r' || b0 == b'\n' {
        Decoded::Key {
            key: Key::Enter,
            consumed: 1,
        }
    } else if b0 == b'\t' {
        Decoded::Key {
            key: Key::Tab,
            consumed: 1,
        }
    } else if b0 == 0x7f || b0 == 0x08 {
        Decoded::Key {
            key: Key::Backspace,
            consumed: 1,
        }
    } else if b0 < 0x20 {
        Decoded::Key {
            key: Key::Ctrl(b0),
            consumed: 1,
        }
    } else if b0 < 0x7f {
        Decoded::Key {
            key: Key::Char(b0 as char),
            consumed: 1,
        }
    } else {
        let len = utf8_len(b0);
        if len == 0 {
            return Decoded::Key {
                key: Key::Unknown,
                consumed: 1,
            };
        }
        if buf.len() < len {
            return Decoded::Incomplete;
        }
        match std::str::from_utf8(&buf[..len]) {
            Ok(s) => match s.chars().next() {
                Some(c) => Decoded::Key {
                    key: Key::Char(c),
                    consumed: len,
                },
                None => Decoded::Key {
                    key: Key::Unknown,
                    consumed: len,
                },
            },
            Err(_) => Decoded::Key {
                key: Key::Unknown,
                consumed: 1,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(input: &[u8]) -> (Key, usize) {
        match decode_key(input) {
            Decoded::Key { key, consumed } => (key, consumed),
            Decoded::Incomplete => panic!("incomplete input {input:?}"),
        }
    }

    #[test]
    fn plain_keys() {
        assert_eq!(one(b"a"), (Key::Char('a'), 1));
        assert_eq!(one(b"\r"), (Key::Enter, 1));
        assert_eq!(one(b"\x7f"), (Key::Backspace, 1));
        assert_eq!(one(b"\x01"), (Key::Ctrl(1), 1));
        assert_eq!(one("é".as_bytes()), (Key::Char('é'), 2));
        assert_eq!(one("漢".as_bytes()), (Key::Char('漢'), 3));
    }

    #[test]
    fn arrows_and_modifiers() {
        assert_eq!(
            one(b"\x1b[A"),
            (Key::Arrow(Direction::Up, Modifiers::default()), 3)
        );
        assert_eq!(
            one(b"\x1b[D"),
            (Key::Arrow(Direction::Left, Modifiers::default()), 3)
        );
        assert_eq!(
            one(b"\x1b[1;5C"),
            (
                Key::Arrow(
                    Direction::Right,
                    Modifiers {
                        ctrl: true,
                        ..Default::default()
                    }
                ),
                6
            )
        );
        assert_eq!(
            one(b"\x1b[1;3A"),
            (
                Key::Arrow(
                    Direction::Up,
                    Modifiers {
                        alt: true,
                        ..Default::default()
                    }
                ),
                6
            )
        );
        assert_eq!(
            one(b"\x1bOA"),
            (Key::Arrow(Direction::Up, Modifiers::default()), 3)
        );
    }

    #[test]
    fn incomplete_sequences() {
        assert!(matches!(decode_key(b"\x1b"), Decoded::Incomplete));
        assert!(matches!(decode_key(b"\x1b["), Decoded::Incomplete));
        assert!(matches!(decode_key(b"\x1b[1;5"), Decoded::Incomplete));
        assert!(matches!(decode_key(b"\x1bO"), Decoded::Incomplete));
        assert!(matches!(decode_key(&[0xc3]), Decoded::Incomplete));
    }

    #[test]
    fn trailing_bytes_are_left_alone() {
        let (key, consumed) = one(b"abc");
        assert_eq!(key, Key::Char('a'));
        assert_eq!(consumed, 1);
        let (key, consumed) = one(b"\x1b[1;5Cxyz");
        assert_eq!(consumed, 6);
        assert!(matches!(key, Key::Arrow(Direction::Right, _)));
    }

    #[test]
    fn mouse_and_paging_keys() {
        assert_eq!(
            one(b"\x1b[<64;10;5M"),
            (
                Key::Mouse(MouseEvent {
                    button: 64,
                    x: 10,
                    y: 5,
                    press: true,
                }),
                11
            )
        );
        assert_eq!(
            one(b"\x1b[<0;4;7m"),
            (
                Key::Mouse(MouseEvent {
                    button: 0,
                    x: 4,
                    y: 7,
                    press: false,
                }),
                9
            )
        );
        let Key::Mouse(wheel) = one(b"\x1b[<64;10;5M").0 else {
            panic!("expected mouse");
        };
        assert!(wheel.is_wheel_up() && wheel.is_wheel() && !wheel.is_wheel_down());
        let Key::Mouse(left) = one(b"\x1b[<0;4;7M").0 else {
            panic!("expected mouse");
        };
        assert!(left.press && !left.is_motion());

        assert_eq!(one(b"\x1b[5~").0, Key::PageUp);
        assert_eq!(one(b"\x1b[6~").0, Key::PageDown);
        assert_eq!(one(b"\x1b[H").0, Key::Home);
        assert_eq!(one(b"\x1b[F").0, Key::End);
        assert_eq!(one(b"\x1b[1~").0, Key::Home);
        assert_eq!(one(b"\x1b[4~").0, Key::End);
        assert_eq!(one(b"\x1bOH").0, Key::Home);
        assert_eq!(one(b"\x1bOF").0, Key::End);
        assert!(matches!(decode_key(b"\x1b[<64;10"), Decoded::Incomplete));
    }

    #[test]
    fn unknown_sequences_consume_properly() {
        let (key, consumed) = one(b"\x1b[3~rest");
        assert_eq!(key, Key::Unknown);
        assert_eq!(consumed, 4);
        let (key, consumed) = one(b"\x1bx");
        assert_eq!(key, Key::Unknown);
        assert_eq!(consumed, 2);
    }
}
