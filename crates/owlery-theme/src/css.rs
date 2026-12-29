// SPDX-License-Identifier: GPL-3.0-or-later

//! Rendering tokens to GTK CSS. Pure string work, no GTK types — split from
//! `provider` precisely so this half is unit-testable without a display.

use crate::palette::{Palette, Semantic};

/// Render the full `@define-color` block: the ten palette tokens in
/// `Palette` field order, then the two semantic ones.
///
/// This string is the *entire* interface between colour values and widgets —
/// widget CSS references `@accent`, `@bg_pane`, … and nothing else — so its
/// names are load-bearing: renaming a token here breaks every stylesheet that
/// uses it. The exact output is pinned by a test in `palette.rs`.
#[must_use]
pub fn define_colors(palette: &Palette, semantic: &Semantic) -> String {
    let rows = [
        ("bg_window", palette.bg_window),
        ("bg_pane", palette.bg_pane),
        ("bg_chrome", palette.bg_chrome),
        ("bg_raised", palette.bg_raised),
        ("border_subtle", palette.border_subtle),
        ("border", palette.border),
        ("text_hi", palette.text_hi),
        ("text_mid", palette.text_mid),
        ("text_lo", palette.text_lo),
        ("accent", palette.accent),
        ("danger", semantic.danger()),
        ("ok", semantic.ok()),
    ];
    let mut out = String::new();
    for (name, value) in rows {
        out.push_str("@define-color ");
        out.push_str(name);
        out.push(' ');
        out.push_str(&value.to_css_hex());
        out.push_str(";\n");
    }
    out
}

/// Resolve a palette into its full stylesheet: semantic colours are derived
/// against the palette's window ground (assert, don't assume), then rendered.
/// The one function the provider needs — and the one a test can call to see
/// exactly what GTK would be handed, display-free.
#[must_use]
pub fn stylesheet(palette: &Palette) -> String {
    define_colors(palette, &Semantic::for_background(palette.bg_window))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::Variant;

    // The exact-string expectation lives in palette.rs (it is full of hex, and
    // that is the one file the CI check exempts). Structural properties of the
    // block are checked here, next to the code.

    #[test]
    fn block_has_all_twelve_tokens_once() {
        for variant in [Variant::Dark, Variant::Light] {
            let block = stylesheet(&Palette::builtin(variant));
            assert_eq!(block.lines().count(), 12, "{variant:?}");
            for name in [
                "bg_window",
                "bg_pane",
                "bg_chrome",
                "bg_raised",
                "border_subtle",
                "border",
                "text_hi",
                "text_mid",
                "text_lo",
                "accent",
                "danger",
                "ok",
            ] {
                let needle = format!("@define-color {name} #");
                assert_eq!(
                    block.matches(&needle).count(),
                    1,
                    "{variant:?}: token {name}"
                );
            }
        }
    }

    #[test]
    fn every_line_is_a_terminated_define_color() {
        let block = stylesheet(&Palette::builtin(Variant::Dark));
        for line in block.lines() {
            assert!(line.starts_with("@define-color "), "{line}");
            assert!(line.ends_with(';'), "{line}");
        }
    }
}
