// SPDX-License-Identifier: GPL-3.0-or-later

//! Owlery's theme layer — the token indirection every colour goes through.
//!
//! The architecture in one paragraph: widgets never see a colour value, only a GTK
//! named colour (`@accent`, `@bg_pane`, …). This crate owns the values, renders
//! them to one `@define-color` block, and installs that block through a single
//! `CssProvider`. A theme switch is regenerate-and-reload of that one provider —
//! live, no restart, no widget rebuild — which is what keeps "match the desktop
//! theme" a small feature instead of a refactor across every widget.
//!
//! Two colour sets, and they are deliberately not peers:
//!
//! - [`Palette`] is the themeable set. Any [`ThemeSource`] backend may produce one.
//! - [`Semantic`] is `danger` and `ok` only. It cannot be produced by a backend —
//!   see its docs for why that is a safety property, not a style preference.
//!
//! Module layout mirrors the testability requirement: everything except
//! [`provider`] is pure and runs under `cargo test` with no display.

pub mod color;
pub mod contrast;
pub mod css;
pub mod desktop;
pub mod palette;
#[cfg(feature = "gtk")]
pub mod provider;
pub mod source;

pub use color::Rgb;
pub use desktop::{DesktopColors, DesktopTheme};
pub use palette::{Palette, Semantic, Variant};
#[cfg(feature = "gtk")]
pub use provider::ThemeManager;
pub use source::{Builtin, ColorScheme, SystemPreference, ThemeSource};
