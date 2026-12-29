// SPDX-License-Identifier: GPL-3.0-or-later

//! Saved profiles shared with the command-line client.
pub use owlery_daemon::profiles::*;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_label_names_a_colour_the_theme_actually_defines() {
        // GTK drops a declaration naming an unknown colour in silence — the
        // `@text_high` bug that shipped an invisible drag icon. A label whose
        // token was renamed in the palette would fail the same way: no error, one
        // chip drawn in the wrong colour, nobody the wiser.
        let sheet = owlery_theme::css::stylesheet(&owlery_theme::palette::Palette::builtin(
            owlery_theme::palette::Variant::Dark,
        ));
        for label in Label::ALL {
            let needle = format!("@define-color {} ", label.ink().token());
            assert!(sheet.contains(&needle), "{label:?}: {needle}");
        }
    }
}
