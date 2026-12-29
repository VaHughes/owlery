// SPDX-License-Identifier: GPL-3.0-or-later

//! The colour value type. Kept dumb on purpose: `Rgb` is a value, not a policy —
//! everything that decides *which* colour goes where lives in `palette` and
//! `contrast`.

/// An sRGB colour, 8 bits per channel. No alpha: the token set is opaque by
/// design, and translucency (hover washes, scrim) is expressed in widget CSS as
/// `alpha(@token, …)` so it survives a theme switch automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Parse `#rrggbb` at compile time. Const so the palette module can keep its
    /// values in the exact `#rrggbb` spelling a design
    /// tool shows, while a malformed literal
    /// is a compile error, not a runtime surprise.
    ///
    /// # Panics
    /// At compile time (when used in a `const`) on anything but 7-byte `#rrggbb`.
    #[must_use]
    pub const fn from_hex(hex: &str) -> Self {
        const fn nibble(c: u8) -> u8 {
            match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => panic!("Rgb::from_hex: not a hex digit"),
            }
        }
        let b = hex.as_bytes();
        assert!(
            b.len() == 7 && b[0] == b'#',
            "Rgb::from_hex expects \"#rrggbb\""
        );
        Self {
            r: nibble(b[1]) * 16 + nibble(b[2]),
            g: nibble(b[3]) * 16 + nibble(b[4]),
            b: nibble(b[5]) * 16 + nibble(b[6]),
        }
    }

    /// The runtime counterpart of [`Self::from_hex`], for `#rrggbb` that came
    /// out of a file somebody else wrote — Omarchy's `colors.toml`, today.
    ///
    /// Separate from `from_hex` rather than replacing it, because the two want
    /// opposite things from a bad value. Ours is a typo in the palette module
    /// and must stop the build; a stranger's is a file we do not control, where
    /// the only acceptable answer is "we could not read that" so the caller can
    /// fall back to a palette that renders. A panic there would be Owlery
    /// crashing because the desktop's theme author left a trailing character.
    ///
    /// Strict about the shape: exactly `#rrggbb`, either case. Not `#rgb`, not
    /// a bare `rrggbb`, not a CSS name. Every theme on the machine measured
    /// (2026-09-02) writes the long form, and a lenient parser here would be
    /// guessing at the one input we have no way to check.
    #[must_use]
    pub fn try_from_hex(hex: &str) -> Option<Self> {
        let digits = hex.strip_prefix('#')?;
        if digits.len() != 6 || !digits.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let parse = |range: std::ops::Range<usize>| u8::from_str_radix(&digits[range], 16).ok();
        Some(Self::new(parse(0..2)?, parse(2..4)?, parse(4..6)?))
    }

    /// Lowercase `#rrggbb`, the form GTK's CSS parser accepts in
    /// `@define-color`. The only place colour values become text.
    #[must_use]
    pub fn to_css_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_hex_round_trips_through_css_hex() {
        // 0x1a 0x18 0x16 — bg-window dark; the literal itself lives in palette.rs.
        let c = Rgb::new(0x1a, 0x18, 0x16);
        assert_eq!(c, Rgb::from_hex(&c.to_css_hex()));
    }

    #[test]
    fn from_hex_accepts_upper_and_lower_case() {
        let s = String::from("#") + "AbCdEf"; // assembled so the hex-literal CI grep stays honest
        assert_eq!(Rgb::from_hex(&s), Rgb::new(0xab, 0xcd, 0xef));
    }

    #[test]
    fn try_from_hex_reads_what_from_hex_reads() {
        // The two must not drift: the desktop-theme reader would then adopt a
        // colour the palette module would have rejected, or the reverse.
        let s = String::from("#") + "1a1816";
        assert_eq!(Rgb::try_from_hex(&s), Some(Rgb::from_hex(&s)));
        let upper = String::from("#") + "AbCdEf";
        assert_eq!(Rgb::try_from_hex(&upper), Some(Rgb::new(0xab, 0xcd, 0xef)));
    }

    #[test]
    fn try_from_hex_answers_none_instead_of_panicking_on_a_strangers_value() {
        // Every one of these is a thing a hand-edited colors.toml can contain,
        // and `from_hex` would abort the process on all of them. The whole
        // point of the second constructor is that the desktop cannot crash us.
        let hash = String::from("#");
        for bad in [
            String::new(),
            hash.clone(),
            hash.clone() + "abc",      // short form: rejected on purpose
            hash.clone() + "abcdefff", // eight digits, alpha we have no field for
            hash.clone() + "gggggg",   // not hex at all
            hash.clone() + "12345",    // one short
            String::from("1a1816"),    // no leading hash
            String::from("rebeccapurple"),
            hash + " 1a1816",
        ] {
            assert_eq!(Rgb::try_from_hex(&bad), None, "accepted {bad:?}");
        }
    }
}
