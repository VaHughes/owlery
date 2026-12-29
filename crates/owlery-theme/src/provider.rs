// SPDX-License-Identifier: GPL-3.0-or-later

//! The one GTK-touching module: installing the resolved theme on a display.
//!
//! Everything here is a thin shell over `css::stylesheet` — that split is what
//! lets the rest of the crate be tested without a display, and it should stay
//! that way: logic added here is logic that can only be verified by eye.

use gtk4::gdk::Display;
use gtk4::CssProvider;

use crate::css;
use crate::source::ThemeSource;

/// Owns the single `CssProvider` that carries Owlery's `@define-color` block,
/// and the current [`ThemeSource`].
///
/// One provider, reloaded in place, is the mechanism that makes a theme
/// switch live: `CssProvider::load_from_string` on an installed provider makes
/// GTK4 restyle every widget referencing the named colours — no restart, no
/// widget rebuild, no add/remove churn on the display. Creating a second
/// provider per switch would work too, but leaks providers and reorders
/// priority subtly; resist it.
pub struct ThemeManager {
    provider: CssProvider,
    source: Box<dyn ThemeSource>,
}

impl ThemeManager {
    /// Install the theme on `display` and hand back the manager that owns it.
    ///
    /// Priority is `APPLICATION`: above the GTK theme (our tokens must win over
    /// Adwaita, which is what actually renders on Omarchy) but below
    /// `USER`, so a user's own `gtk-4.0/gtk.css` hackery can still override us —
    /// their machine, their last word.
    pub fn install(display: &Display, source: Box<dyn ThemeSource>) -> Self {
        let provider = CssProvider::new();
        provider.load_from_string(&css::stylesheet(&source.palette()));
        gtk4::style_context_add_provider_for_display(
            display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        Self { provider, source }
    }

    /// Switch to a different source (the user changed mode) and repaint.
    pub fn set_source(&mut self, source: Box<dyn ThemeSource>) {
        self.source = source;
        self.reload();
    }

    /// Re-resolve the current source and repaint. This is the entry point the
    /// "theme changed" event calls — the same source can resolve differently
    /// over time (the desktop flipped light/dark, `colors.toml` was swapped),
    /// and per the `ThemeSource` contract it re-reads on every call.
    pub fn reload(&self) {
        self.provider
            .load_from_string(&css::stylesheet(&self.source.palette()));
    }
}
