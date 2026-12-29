// SPDX-License-Identifier: GPL-3.0-or-later

//! WCAG 2.x contrast maths, and the lightness nudge that keeps [`crate::Semantic`]
//! readable on any ground.
//!
//! The semantic colours' contrast is *asserted, not assumed*: a
//! themed background we did not choose must not be able to render the host-key
//! red unreadable. So instead of trusting the shipped values, every resolution
//! runs them through [`ensure_contrast`], which keeps the hue (the colour still
//! reads as "our red") and moves only lightness until the ratio is met.

use crate::color::Rgb;

/// The WCAG AA threshold for normal text. Used as the floor for `danger`/`ok`
/// because alarm text is exactly the text that must never be borderline.
pub const MIN_SEMANTIC_CONTRAST: f64 = 4.5;

/// The same 4.5:1, applied to the *palette's* text and accent tokens when they
/// were derived from a desktop theme rather than drawn by us.
///
/// A separate name for the same number on purpose: the two are the same
/// threshold today for the same reason, and the day one of them moves — an
/// alarm colour held to AAA, say — the other must not move with it silently.
pub const MIN_TEXT_CONTRAST: f64 = 4.5;

/// Where a background stops counting as dark and starts counting as light:
/// relative luminance 0.179, the point at which black and white text contrast
/// against it equally.
///
/// Named once because two callers need the same answer and would drift apart
/// as two literals. [`crate::Semantic::for_background`] uses it to pick which
/// base red and green to start from; [`crate::DesktopTheme`] uses it to decide
/// which builtin palette a desktop's ground falls back toward. It is the
/// ground's own luminance, never a [`crate::Variant`], because a theme file is
/// only colours — see `desktop.rs` for why Omarchy's own `mode` key cannot be
/// relied on.
pub const GROUND_CROSSOVER: f64 = 0.179;

/// WCAG relative luminance of an sRGB colour, 0.0 (black) to 1.0 (white).
#[must_use]
pub fn relative_luminance(c: Rgb) -> f64 {
    fn channel(v: u8) -> f64 {
        let s = f64::from(v) / 255.0;
        if s <= 0.039_28 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b)
}

/// WCAG contrast ratio between two colours: 1.0 (identical) to 21.0
/// (black on white). Symmetric in its arguments.
#[must_use]
pub fn contrast_ratio(a: Rgb, b: Rgb) -> f64 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Return `fg` if it already meets `min_ratio` against `bg`; otherwise blend it
/// toward black or white — whichever pole contrasts better with `bg` — by the
/// smallest step that meets the ratio.
///
/// Blending in sRGB rather than converting through HSL is a deliberate trade:
/// it drifts saturation slightly, but it is monotonic (each step can only raise
/// the ratio), simple enough to trust in a safety path, and preserves hue, which
/// is the property that matters — an adjusted danger colour must still read as
/// red, just darker or lighter.
///
/// Termination: the worst background for contrast (luminance ≈ 0.179) still
/// gives one of the poles a ratio of about 4.58, so for `min_ratio` up to that
/// the search always succeeds. For a higher requested ratio the best pole is
/// returned even if it falls short — the caller asked for more contrast than
/// any colour can deliver on that ground, and pure black/white is the closest
/// physics allows.
#[must_use]
pub fn ensure_contrast(fg: Rgb, bg: Rgb, min_ratio: f64) -> Rgb {
    if contrast_ratio(fg, bg) >= min_ratio {
        return fg;
    }
    let pole = if relative_luminance(bg) <= GROUND_CROSSOVER {
        Rgb::new(255, 255, 255)
    } else {
        Rgb::new(0, 0, 0)
    };
    let mut adjusted = fg;
    // 256 steps ≈ one channel quantum per step: fine enough that we stop at
    // (not far past) the threshold, coarse enough to be obviously bounded.
    for step in 1..=256u32 {
        adjusted = mix(fg, pole, f64::from(step) / 256.0);
        if contrast_ratio(adjusted, bg) >= min_ratio {
            return adjusted;
        }
    }
    adjusted
}

/// Linear blend `a → b` in 8-bit sRGB, `t` in 0.0..=1.0.
///
/// Crate-visible rather than private because `desktop` builds its whole tonal
/// ladder out of it — a desktop theme gives us two grounds and we derive the
/// other eight tokens by stepping between them. Not `pub`: it is an
/// implementation detail of how we *derive* colour, and widgets get tokens.
pub(crate) fn mix(a: Rgb, b: Rgb, t: f64) -> Rgb {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn lerp(a: u8, b: u8, t: f64) -> u8 {
        (f64::from(a) + (f64::from(b) - f64::from(a)) * t).round() as u8
    }
    Rgb::new(lerp(a.r, b.r, t), lerp(a.g, b.g, t), lerp(a.b, b.b, t))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLACK: Rgb = Rgb::new(0, 0, 0);
    const WHITE: Rgb = Rgb::new(255, 255, 255);

    #[test]
    fn black_on_white_is_twenty_one() {
        let r = contrast_ratio(BLACK, WHITE);
        assert!((r - 21.0).abs() < 1e-9, "got {r}");
    }

    #[test]
    fn identical_colours_are_one() {
        let g = Rgb::new(128, 128, 128);
        let r = contrast_ratio(g, g);
        assert!((r - 1.0).abs() < 1e-9, "got {r}");
    }

    #[test]
    fn known_wcag_boundary_grey() {
        // rgb(118,118,118) on white is the canonical "just passes AA" grey:
        // every published WCAG checker reports ~4.54:1.
        let grey = Rgb::new(118, 118, 118);
        let r = contrast_ratio(grey, WHITE);
        assert!((r - 4.54).abs() < 0.01, "got {r}");
    }

    #[test]
    fn ratio_is_symmetric() {
        let a = Rgb::new(30, 60, 200);
        let b = Rgb::new(240, 230, 210);
        assert!((contrast_ratio(a, b) - contrast_ratio(b, a)).abs() < 1e-12);
    }

    #[test]
    fn ensure_contrast_leaves_passing_colours_untouched() {
        let fg = Rgb::new(118, 118, 118); // 4.54:1 on white — already past 4.5
        assert_eq!(ensure_contrast(fg, WHITE, MIN_SEMANTIC_CONTRAST), fg);
    }

    #[test]
    fn ensure_contrast_darkens_on_a_light_ground() {
        // A washed-out red on white: far below 4.5:1 until darkened.
        let fg = Rgb::new(255, 120, 120);
        let out = ensure_contrast(fg, WHITE, MIN_SEMANTIC_CONTRAST);
        assert!(contrast_ratio(out, WHITE) >= MIN_SEMANTIC_CONTRAST);
        assert!(
            relative_luminance(out) < relative_luminance(fg),
            "should have moved toward black"
        );
        // Hue survives: still clearly red-dominant.
        assert!(out.r > out.g && out.r > out.b);
    }

    #[test]
    fn ensure_contrast_lightens_on_a_dark_ground() {
        let fg = Rgb::new(90, 20, 20); // deep red, unreadable on near-black
        let bg = Rgb::new(20, 18, 16);
        let out = ensure_contrast(fg, bg, MIN_SEMANTIC_CONTRAST);
        assert!(contrast_ratio(out, bg) >= MIN_SEMANTIC_CONTRAST);
        assert!(relative_luminance(out) > relative_luminance(fg));
        assert!(out.r > out.g && out.r > out.b);
    }

    #[test]
    fn ensure_contrast_hits_close_to_the_threshold_not_far_past_it() {
        // The nudge should stop near the minimum: overshooting to pure white
        // would technically pass but abandon the colour's identity.
        let fg = Rgb::new(255, 120, 120);
        let out = ensure_contrast(fg, WHITE, MIN_SEMANTIC_CONTRAST);
        assert!(contrast_ratio(out, WHITE) < 5.0, "overshot the threshold");
    }

    #[test]
    fn impossible_ratio_returns_the_best_pole() {
        // Mid-grey ground: no colour reaches 10:1 against it. Best effort is
        // whichever pole contrasts more, here white.
        let bg = Rgb::new(120, 120, 120);
        let out = ensure_contrast(Rgb::new(120, 120, 120), bg, 10.0);
        assert_eq!(out, BLACK);
    }
}
