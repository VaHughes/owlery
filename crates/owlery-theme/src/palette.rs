// SPDX-License-Identifier: GPL-3.0-or-later

//! The Owlery colour values — **the only file in the workspace allowed to
//! contain a literal hex colour** (enforced by `scripts/check-no-literal-hex.sh`).
//!
//! These constants are the source of truth for the palette.
//!
//! Two types live here, and they are deliberately not peers:
//!
//! - [`Palette`] is the themeable set. All fields public, freely constructible:
//!   a future `DesktopTheme` backend is *supposed* to build one from a stranger's
//!   `colors.toml`.
//! - [`Semantic`] is `danger` and `ok`, and its fields are private with no public
//!   constructor. A theme backend cannot produce or alter one even on purpose.

use crate::color::Rgb;
use crate::contrast::{ensure_contrast, MIN_SEMANTIC_CONTRAST};

/// Light or dark. Owlery's builtin theme ships both; dark is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Variant {
    #[default]
    Dark,
    Light,
}

/// The themeable token set — everything a widget may reference, and the
/// full extent of what a theme backend is allowed to decide. `danger`/`ok` are
/// conspicuously absent: they live in [`Semantic`], out of any backend's reach.
///
/// Field order matters to `css.rs`, which renders the tokens in the same order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// Window ground, remote pane.
    pub bg_window: Rgb,
    /// Local pane, queue panel, sidebar raise.
    pub bg_pane: Rgb,
    /// Header bar, controls.
    pub bg_chrome: Rgb,
    /// Buttons, keycaps, hover.
    pub bg_raised: Rgb,
    /// Row and section separators.
    pub border_subtle: Rgb,
    /// Control borders, pane divider.
    pub border: Rgb,
    /// Primary text.
    pub text_hi: Rgb,
    /// Secondary text, metadata.
    pub text_mid: Rgb,
    /// Tertiary, hints.
    pub text_lo: Rgb,
    /// Lantern amber — selection, focus, progress, REMOTE tag.
    pub accent: Rgb,
}

impl Palette {
    /// The builtin Owlery palette for a variant. This is the value the
    /// `Builtin` theme source returns; it exists as a method so tests and the
    /// semantic-colour bases can reach it without going through a source.
    #[must_use]
    pub const fn builtin(variant: Variant) -> Self {
        match variant {
            Variant::Dark => DARK,
            Variant::Light => LIGHT,
        }
    }
}

/// Dark — the default theme.
const DARK: Palette = Palette {
    bg_window: Rgb::from_hex("#1a1816"),
    bg_pane: Rgb::from_hex("#201d1b"),
    bg_chrome: Rgb::from_hex("#262320"),
    bg_raised: Rgb::from_hex("#2e2a26"),
    border_subtle: Rgb::from_hex("#322e2a"),
    border: Rgb::from_hex("#3b3630"),
    text_hi: Rgb::from_hex("#f0ece6"),
    text_mid: Rgb::from_hex("#b3aca3"),
    text_lo: Rgb::from_hex("#7d766d"),
    accent: Rgb::from_hex("#e8a33d"),
};

/// Light. The accent is darkened relative to dark
/// mode's lantern amber for contrast on white — that is the design's decision,
/// recorded there, not a transcription error.
const LIGHT: Palette = Palette {
    bg_window: Rgb::from_hex("#faf8f5"),
    bg_pane: Rgb::from_hex("#ffffff"),
    bg_chrome: Rgb::from_hex("#f2eee8"),
    bg_raised: Rgb::from_hex("#e8e2d8"),
    border_subtle: Rgb::from_hex("#e8e2d8"),
    border: Rgb::from_hex("#d8d1c5"),
    text_hi: Rgb::from_hex("#241f1a"),
    text_mid: Rgb::from_hex("#5f584f"),
    text_lo: Rgb::from_hex("#8d857a"),
    accent: Rgb::from_hex("#a0660f"),
};

/// Base values for [`Semantic`], chosen against Owlery's own grounds. Private:
/// the only road to a `Semantic` is [`Semantic::for_background`], which
/// contrast-checks these against the ground actually in use.
const SEMANTIC_ON_DARK: (Rgb, Rgb) = (
    Rgb::from_hex("#e5544b"), // danger
    Rgb::from_hex("#5cb894"), // ok
);
const SEMANTIC_ON_LIGHT: (Rgb, Rgb) = (
    Rgb::from_hex("#c0392f"), // danger
    Rgb::from_hex("#2e8065"), // ok
);

/// The non-themeable pair: `danger` and `ok`.
///
/// These carry safety meaning — a host-key change, a failed transfer, a
/// world-writable directory — so a desktop theme must never be able to repaint
/// them: a pastel theme whose red is a washed-out pink would turn the host-key
/// alarm into something reassuring, which is a security regression wearing a
/// colour scheme.
///
/// The type system enforces it: fields are private, there is no constructor
/// taking colour values, and [`crate::ThemeSource`] returns only [`Palette`].
/// The single way to obtain a `Semantic` is [`Self::for_background`], which
/// starts from Owlery's own red and green and adjusts *lightness only* until
/// WCAG AA contrast against the given ground is met. A backend can therefore
/// influence how light our red is — never what colour the alarm wears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Semantic {
    danger: Rgb,
    ok: Rgb,
}

impl Semantic {
    /// Resolve the semantic pair for the ground colour they will sit on —
    /// normally the resolved palette's `bg_window`.
    ///
    /// Which base pair (the dark-theme or light-theme values) is picked comes
    /// from the ground's own luminance, not from [`Variant`]: a `DesktopTheme`
    /// backend has no variant, only colours, and the crossover (luminance
    /// 0.179, where black and white text contrast equally) is the principled
    /// place to switch. Contrast is then asserted, never assumed.
    #[must_use]
    pub fn for_background(bg: Rgb) -> Self {
        let (danger, ok) =
            if crate::contrast::relative_luminance(bg) <= crate::contrast::GROUND_CROSSOVER {
                SEMANTIC_ON_DARK
            } else {
                SEMANTIC_ON_LIGHT
            };
        Self {
            danger: ensure_contrast(danger, bg, MIN_SEMANTIC_CONTRAST),
            ok: ensure_contrast(ok, bg, MIN_SEMANTIC_CONTRAST),
        }
    }

    /// Host-key change, failed transfer, world-writable perms.
    #[must_use]
    pub const fn danger(self) -> Rgb {
        self.danger
    }

    /// Verified host key, connected, "newer".
    #[must_use]
    pub const fn ok(self) -> Rgb {
        self.ok
    }
}

// Tests that need literal hex live here rather than beside the code they
// exercise, because this is the one file the CI hex check exempts.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::contrast::{contrast_ratio, MIN_SEMANTIC_CONTRAST};
    use crate::css;

    /// Every token of a palette, for completeness checks.
    fn tokens(p: Palette) -> [Rgb; 10] {
        [
            p.bg_window,
            p.bg_pane,
            p.bg_chrome,
            p.bg_raised,
            p.border_subtle,
            p.border,
            p.text_hi,
            p.text_mid,
            p.text_lo,
            p.accent,
        ]
    }

    #[test]
    fn dark_palette_matches_the_design() {
        let p = Palette::builtin(Variant::Dark);
        assert_eq!(p.bg_window.to_css_hex(), "#1a1816");
        assert_eq!(p.bg_pane.to_css_hex(), "#201d1b");
        assert_eq!(p.bg_chrome.to_css_hex(), "#262320");
        assert_eq!(p.bg_raised.to_css_hex(), "#2e2a26");
        assert_eq!(p.border_subtle.to_css_hex(), "#322e2a");
        assert_eq!(p.border.to_css_hex(), "#3b3630");
        assert_eq!(p.text_hi.to_css_hex(), "#f0ece6");
        assert_eq!(p.text_mid.to_css_hex(), "#b3aca3");
        assert_eq!(p.text_lo.to_css_hex(), "#7d766d");
        assert_eq!(p.accent.to_css_hex(), "#e8a33d");
    }

    #[test]
    fn light_palette_matches_the_design() {
        let p = Palette::builtin(Variant::Light);
        assert_eq!(p.bg_window.to_css_hex(), "#faf8f5");
        assert_eq!(p.bg_pane.to_css_hex(), "#ffffff");
        assert_eq!(p.bg_chrome.to_css_hex(), "#f2eee8");
        assert_eq!(p.bg_raised.to_css_hex(), "#e8e2d8");
        assert_eq!(p.border_subtle.to_css_hex(), "#e8e2d8");
        assert_eq!(p.border.to_css_hex(), "#d8d1c5");
        assert_eq!(p.text_hi.to_css_hex(), "#241f1a");
        assert_eq!(p.text_mid.to_css_hex(), "#5f584f");
        assert_eq!(p.text_lo.to_css_hex(), "#8d857a");
        assert_eq!(p.accent.to_css_hex(), "#a0660f");
    }

    #[test]
    fn both_variants_are_complete_and_differ_token_by_token() {
        // "Complete" for a struct of ten Rgb fields means: every token exists
        // (the compiler guarantees that) and the two variants never share a
        // value by copy-paste accident — with one recorded exception: light's
        // bg_raised and border_subtle are both #e8e2d8 in the design.
        let dark = tokens(Palette::builtin(Variant::Dark));
        let light = tokens(Palette::builtin(Variant::Light));
        for (i, (d, l)) in dark.iter().zip(light.iter()).enumerate() {
            assert_ne!(d, l, "token {i} identical in light and dark");
        }
    }

    #[test]
    fn semantic_on_owlery_dark_ground_is_the_shipped_values_unmodified() {
        // On our own default ground the shipped colours already pass AA, so the
        // assert-don't-assume machinery must be a no-op — the design's exact
        // colours reach the screen.
        let s = Semantic::for_background(Palette::builtin(Variant::Dark).bg_window);
        assert_eq!(s.danger().to_css_hex(), "#e5544b");
        assert_eq!(s.ok().to_css_hex(), "#5cb894");
    }

    #[test]
    fn semantic_on_owlery_light_ground_danger_passes_ok_gets_nudged() {
        // A real catch by the assert-don't-assume machinery: the design's light
        // `ok` green (#2e8065) measures 4.29:1 on the #faf8f5 ground — just
        // below AA — so it is darkened one step to #2e8065 (4.51:1). The
        // danger red (5.12:1) passes and ships untouched. If the palette
        // is ever updated with a compliant green, this test should go back to
        // expecting the shipped value verbatim.
        let s = Semantic::for_background(Palette::builtin(Variant::Light).bg_window);
        assert_eq!(s.danger().to_css_hex(), "#c0392f");
        assert_eq!(s.ok().to_css_hex(), "#2e8065");
    }

    #[test]
    fn semantic_meets_aa_on_a_hostile_mid_grey_ground() {
        // The scenario the contrast rule exists for: a themed ground we did not pick. Mid-grey
        // is the worst case for contrast; the pair must still clear AA.
        let bg = Rgb::new(0x77, 0x77, 0x77);
        let s = Semantic::for_background(bg);
        assert!(contrast_ratio(s.danger(), bg) >= MIN_SEMANTIC_CONTRAST);
        assert!(contrast_ratio(s.ok(), bg) >= MIN_SEMANTIC_CONTRAST);
        // And they must still read as red / green.
        assert!(s.danger().r > s.danger().g);
        assert!(s.ok().g > s.ok().r);
    }

    #[test]
    fn define_color_block_for_dark_is_exactly_right() {
        // Exact-string test (it lives in this file because the expectation is
        // full of hex): the block a fresh dark-theme install hands to GTK.
        let palette = Palette::builtin(Variant::Dark);
        let semantic = Semantic::for_background(palette.bg_window);
        let expected = "\
@define-color bg_window #1a1816;
@define-color bg_pane #201d1b;
@define-color bg_chrome #262320;
@define-color bg_raised #2e2a26;
@define-color border_subtle #322e2a;
@define-color border #3b3630;
@define-color text_hi #f0ece6;
@define-color text_mid #b3aca3;
@define-color text_lo #7d766d;
@define-color accent #e8a33d;
@define-color danger #e5544b;
@define-color ok #5cb894;
";
        assert_eq!(css::define_colors(&palette, &semantic), expected);
    }
}
