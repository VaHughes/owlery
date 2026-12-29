// SPDX-License-Identifier: GPL-3.0-or-later

//! The `ThemeSource` seam — one trait, three planned implementations, only the
//! first at launch.
//!
//! The user picks the mode explicitly; we never guess between them. Planned
//! implementations, in order:
//!
//! 1. [`Builtin`] — the Owlery palette, light + dark. Default. This file.
//! 2. `SystemPreference` — follow the desktop's light/dark signal (GTK4's
//!    `gnome-color-scheme` via `GtkSettings`), keep our hues: it holds the
//!    [`Variant`] it reads from the desktop and returns the matching builtin
//!    palette. Lands as soon as there is a window worth looking at.
//! 3. [`crate::DesktopTheme`] — read
//!    `~/.local/state/omarchy/current/theme/colors.toml` and map it (`accent` →
//!    accent, `background`/`foreground` → grounds and text). Lives in
//!    [`crate::desktop`] rather than here, because it is the only source that
//!    touches the filesystem and this module stays pure; see its docs for why
//!    `color1`/`color2` are *not* mapped onto `danger`/`ok`, and for the
//!    inotify watch on `.../current/theme.name` that drives it.
//!
//! All three slot in with no changes elsewhere: they are `palette()` producers,
//! and the change-notification path is a separate internal event ("the theme
//! changed") that simply re-asks the current source — the UI never learns which
//! mechanism fired it.

use crate::palette::{Palette, Variant};

/// What the desktop says about light and dark — all three answers it can give.
///
/// The shape of `org.freedesktop.appearance color-scheme`, which is the only
/// signal that actually carries the distinction. A boolean cannot: "the desktop
/// asked for light" and "the desktop said nothing" both arrive as `false`, and
/// those deserve different answers from a design that is dark-first.
///
/// It lives here, in the crate with no toolkit and no bus, because *what to do
/// about each answer* is a decision and decisions are testable. Reading the
/// portal is plumbing and lives in the GTK layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorScheme {
    /// The desktop has no opinion. Owlery's own default applies, which is dark
    /// — the design is dark first and the light palette is the
    /// derived one.
    #[default]
    NoPreference,
    PrefersDark,
    PrefersLight,
}

impl ColorScheme {
    /// The portal's own numbering: 0 no preference, 1 dark, 2 light.
    ///
    /// Anything else is `NoPreference` rather than a panic or a guess. This is
    /// a value from another process on a spec that can gain members, and the
    /// safe reading of an unknown answer is "it did not tell us".
    #[must_use]
    pub const fn from_portal(n: u32) -> ColorScheme {
        match n {
            1 => ColorScheme::PrefersDark,
            2 => ColorScheme::PrefersLight,
            _ => ColorScheme::NoPreference,
        }
    }

    /// Which of our two palettes this asks for.
    ///
    /// **No preference means dark.** That is the whole point of carrying three
    /// states instead of a boolean: the design is drawn dark-first, so a desktop
    /// that has not asked for anything gets the design as designed rather than
    /// the derived light variant by accident.
    #[must_use]
    pub const fn variant(self) -> Variant {
        match self {
            ColorScheme::PrefersLight => Variant::Light,
            ColorScheme::NoPreference | ColorScheme::PrefersDark => Variant::Dark,
        }
    }
}

/// Something that can resolve the current [`Palette`].
///
/// Returns `Palette` and **only** `Palette` — never [`crate::Semantic`]. That
/// asymmetry is the point of the trait's shape: it is what makes "a theme
/// backend repainted the danger colour" unrepresentable, rather than merely
/// discouraged.
pub trait ThemeSource {
    /// The palette this source currently resolves to. Called again after every
    /// theme-changed event, so implementations should re-read their input
    /// rather than cache stale state.
    fn palette(&self) -> Palette;
}

/// Follow the desktop's light/dark preference, keeping our hues.
///
/// Holds the [`ColorScheme`] rather than reading the desktop itself, and that
/// split is deliberate: this crate stays usable without GTK or a bus, and
/// *what* signals a change stays swappable. The GTK layer reads the appearance
/// portal, calls [`SystemPreference::set_scheme`], and then fires the one
/// internal "theme changed" event — `ThemeManager::reload` — which re-asks this
/// source. Nothing in the UI learns which mechanism fired it.
///
/// Shared by an `Arc`, so the watcher and the manager hold the same value: a
/// source that had been *replaced* on every change would work too, but then the
/// change path and the initial path would be different code.
#[derive(Debug, Clone, Default)]
pub struct SystemPreference {
    /// The `ColorScheme` as a `u8`, so it can be shared and updated without a
    /// lock. Only ever written through [`SystemPreference::set_scheme`], so the
    /// only values in it are ones that came from the enum.
    scheme: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl SystemPreference {
    #[must_use]
    pub fn new(scheme: ColorScheme) -> Self {
        let me = Self::default();
        me.set_scheme(scheme);
        me
    }

    /// Record what the desktop now says. The caller then reloads.
    pub fn set_scheme(&self, scheme: ColorScheme) {
        let n = match scheme {
            ColorScheme::NoPreference => 0,
            ColorScheme::PrefersDark => 1,
            ColorScheme::PrefersLight => 2,
        };
        self.scheme.store(n, std::sync::atomic::Ordering::Relaxed);
    }

    /// What it currently says.
    #[must_use]
    pub fn scheme(&self) -> ColorScheme {
        ColorScheme::from_portal(u32::from(
            self.scheme.load(std::sync::atomic::Ordering::Relaxed),
        ))
    }

    /// Whether that resolves to the dark palette.
    #[must_use]
    pub fn is_dark(&self) -> bool {
        self.scheme().variant() == Variant::Dark
    }
}

impl ThemeSource for SystemPreference {
    fn palette(&self) -> Palette {
        // Our variants, not the desktop's colours. Following the *preference*
        // is a different thing from adopting a palette — `DesktopTheme`
        // is the one that takes the colours, and it is a separate decision the
        // user makes explicitly.
        Palette::builtin(self.scheme().variant())
    }
}

/// The Owlery palette, in the requested variant.
/// Dark is the default, matching the design.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Builtin {
    pub variant: Variant,
}

impl Builtin {
    #[must_use]
    pub const fn new(variant: Variant) -> Self {
        Self { variant }
    }
}

impl ThemeSource for Builtin {
    fn palette(&self) -> Palette {
        Palette::builtin(self.variant)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_defaults_to_dark() {
        assert_eq!(
            Builtin::default().palette(),
            Palette::builtin(Variant::Dark)
        );
    }

    #[test]
    fn builtin_resolves_the_requested_variant() {
        assert_eq!(
            Builtin::new(Variant::Light).palette(),
            Palette::builtin(Variant::Light)
        );
    }

    #[test]
    fn system_preference_follows_the_desktop_and_keeps_our_hues() {
        let pref = SystemPreference::new(ColorScheme::PrefersDark);
        assert_eq!(pref.palette(), Palette::builtin(Variant::Dark));

        pref.set_scheme(ColorScheme::PrefersLight);
        assert_eq!(
            pref.palette(),
            Palette::builtin(Variant::Light),
            "the source must re-read, not cache — the manager only calls palette() again"
        );
    }

    #[test]
    fn a_clone_sees_the_same_preference() {
        // The watcher holds one clone and the manager another. If they were
        // independent, a change would update the copy nobody asks.
        let pref = SystemPreference::new(ColorScheme::PrefersDark);
        let watcher = pref.clone();
        watcher.set_scheme(ColorScheme::PrefersLight);
        assert!(!pref.is_dark());
        assert_eq!(pref.palette(), Palette::builtin(Variant::Light));
    }

    // ---- the three answers a desktop can give -------------------------------

    #[test]
    fn a_desktop_with_no_opinion_gets_the_design_as_designed() {
        // The reason this is an enum and not a bool. The design draws
        // dark first and derives light from it, so "nobody said" must not
        // silently land on the derived one.
        assert_eq!(ColorScheme::NoPreference.variant(), Variant::Dark);
        assert_eq!(
            SystemPreference::new(ColorScheme::NoPreference).palette(),
            Palette::builtin(Variant::Dark)
        );
        assert_eq!(
            SystemPreference::default().palette(),
            Palette::builtin(Variant::Dark),
            "and that is what an unset preference is, too"
        );
    }

    #[test]
    fn asking_for_light_is_not_the_same_as_asking_for_nothing() {
        // The distinction a boolean cannot carry, and the whole bug: watching
        // `gtk-application-prefer-dark-theme` gave `false` for both, so Owlery
        // came up light on a desktop that had explicitly asked for dark.
        assert_eq!(ColorScheme::PrefersLight.variant(), Variant::Light);
        assert_ne!(
            ColorScheme::PrefersLight.variant(),
            ColorScheme::NoPreference.variant()
        );
    }

    #[test]
    fn the_portal_numbering_is_the_portals_and_unknown_means_unknown() {
        // 0 no preference, 1 dark, 2 light — `org.freedesktop.appearance`.
        assert_eq!(ColorScheme::from_portal(0), ColorScheme::NoPreference);
        assert_eq!(ColorScheme::from_portal(1), ColorScheme::PrefersDark);
        assert_eq!(ColorScheme::from_portal(2), ColorScheme::PrefersLight);
        // A value from another process on a spec that can gain members. The
        // safe reading of an answer we do not understand is "it did not tell
        // us", never a guess at which side it meant.
        assert_eq!(ColorScheme::from_portal(3), ColorScheme::NoPreference);
        assert_eq!(
            ColorScheme::from_portal(u32::MAX),
            ColorScheme::NoPreference
        );
    }

    #[test]
    fn the_scheme_survives_the_trip_through_the_shared_atomic() {
        // It is stored as a `u8` so it can be shared without a lock; this is
        // what notices if the two mappings ever disagree.
        for scheme in [
            ColorScheme::NoPreference,
            ColorScheme::PrefersDark,
            ColorScheme::PrefersLight,
        ] {
            let pref = SystemPreference::new(scheme);
            assert_eq!(pref.scheme(), scheme);
            assert_eq!(pref.palette(), Palette::builtin(scheme.variant()));
        }
    }

    #[test]
    fn following_the_preference_is_not_adopting_the_desktops_colours() {
        // `SystemPreference` picks between *our* two palettes. Taking the
        // desktop's actual colours is `DesktopTheme`, a separate mode the user
        // chooses — and one that must never reach `Semantic`.
        let light = SystemPreference::new(ColorScheme::PrefersLight).palette();
        assert_eq!(light, Palette::builtin(Variant::Light));
        assert_ne!(light, Palette::builtin(Variant::Dark));
    }

    // Compile-time proof the trait stays dyn-compatible: the manager holds a
    // `Box<dyn ThemeSource>` so the mode can change at runtime.
    #[test]
    fn theme_source_is_dyn_compatible() {
        fn assert_dyn(_: Option<Box<dyn ThemeSource>>) {}
        assert_dyn(None);
    }
}
