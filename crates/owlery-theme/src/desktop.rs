// SPDX-License-Identifier: GPL-3.0-or-later

//! `DesktopTheme` — the third [`ThemeSource`]:
//! wear the colours of whatever Omarchy theme the desktop is currently wearing.
//!
//! **Why we read a file at all.** The obvious answer — "use standard GTK named
//! colours and it themes itself" — is false here.
//! Every Omarchy theme ships a `gtk.css`, but nothing wires it in: there is no
//! `~/.config/gtk-4.0/gtk.css` and Omarchy does not create one, so GTK apps
//! render in stock Adwaita no matter which theme is set. The machine-readable
//! contract the rest of the desktop already consumes is
//! `~/.local/state/omarchy/current/theme/colors.toml`, so that is what we read.
//!
//! # What this module is *not* allowed to do
//!
//! `colors.toml` carries `color1` and `color2` — ANSI red and green — and the
//! obvious mapping is `color1` → `danger`, `color2` → `ok`. **We do not do
//! that, and the type system will not let us**: [`ThemeSource`] returns
//! [`Palette`] and only [`Palette`], and [`crate::Semantic`]'s single
//! constructor is `for_background`. See the bottom of this file for the reason
//! stated as a test. The short
//! version, with the evidence to hand: one real theme
//! has `color1` a near-black maroon and `color2`
//! a *red* — mapping it would paint "verified host key" and "connected" in the
//! colour of alarm. A pastel theme goes the other way and repaints the
//! host-key alarm into something reassuring. Either is a security regression
//! wearing a colour scheme.
//!
//! What the desktop *does* get to decide is the ground the alarm sits on, and
//! that is not nothing: `Semantic::for_background` picks its base pair from the
//! ground's luminance and then holds it to WCAG AA against it. So a desktop
//! theme can make our red lighter or darker. It cannot make it not red.
//!
//! # Deriving ten tokens from three colours
//!
//! A theme gives us `background`, `foreground` and `accent`; [`Palette`] wants
//! ten. The rule is one line — **every ground is the background stepped toward
//! the text colour, and every dimmed text is the foreground stepped back toward
//! the background** — and it needs no light/dark branch, because "toward the
//! text" already points the right way on either. It is also not invented:
//! measured against Owlery's own dark palette, our hand-drawn ladder
//! *is* this ladder to within five units per channel, which is why the
//! fractions below are the ones they are — the residual is the design warming
//! slightly as it lightens, which one linear ramp cannot reproduce and does not
//! need to. The light table is deliberately *not* reproduced: its `bg_pane` is
//! lighter than its `bg_window`, a hand-tuned decision that cannot be inferred
//! from two colours, and guessing at it would make the desktop mode look like a
//! bug rather than like a rule.
//!
//! # Why the light/dark decision is luminance and not the file's `mode` key
//!
//! `colors.toml` can carry a `mode` key. Few themes have one, and it is the wrong shape of authority
//! anyway — whether text is readable on a ground is a property of the ground,
//! not of a label. `contrast::GROUND_CROSSOVER` is the same crossover
//! `Semantic` already uses, so the two cannot disagree about which side of the
//! line a theme is on.

use std::path::{Path, PathBuf};

use crate::color::Rgb;
use crate::contrast::{
    ensure_contrast, mix, relative_luminance, GROUND_CROSSOVER, MIN_TEXT_CONTRAST,
};
use crate::palette::{Palette, Variant};
use crate::source::ThemeSource;

/// The current theme's palette file, relative to the XDG state home.
///
/// `current/theme` is a symlink `omarchy-theme-set` re-points on every change,
/// so this one path is always the live theme — we never enumerate the theme
/// directory and never learn a theme's name.
const COLORS_RELATIVE: &str = "omarchy/current/theme/colors.toml";

/// The file rewritten on every theme change, and therefore the thing to watch.
const THEME_NAME_RELATIVE: &str = "omarchy/current/theme.name";

/// `$XDG_STATE_HOME`, or `$HOME/.local/state`, or nothing.
///
/// Hand-rolled rather than pulling in a directories crate: this is the whole of
/// the XDG state spec that we use, and the theme crate has no dependencies at
/// all today — it is linked by the daemon precisely because it drags nothing
/// in. An empty variable is treated as unset, which is what the spec says.
fn state_home() -> Option<PathBuf> {
    match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => {
            let home = std::env::var_os("HOME")?;
            if home.is_empty() {
                return None;
            }
            Some(PathBuf::from(home).join(".local").join("state"))
        }
    }
}

/// The two paths under a given state home.
///
/// Split out from the public pair so that the *shape* of them — that
/// `theme.name` sits beside the `current/theme` symlink rather than inside the
/// theme it points at, which is the whole reason the watch goes on one and the
/// read on the other — is a unit test rather than something that only holds on
/// a machine with an Omarchy on it. The alternative, a test that sets
/// `XDG_STATE_HOME`, is worse than it looks: `set_var` races every other
/// thread's `var`, and a test suite is threads.
fn under(state: &Path, relative: &str) -> PathBuf {
    state.join(relative)
}

/// Where the live theme's palette lives. `None` on a machine with no state home.
#[must_use]
pub fn colors_path() -> Option<PathBuf> {
    Some(under(&state_home()?, COLORS_RELATIVE))
}

/// **What a live-repaint watcher must watch**, and the reason this function is
/// public rather than an internal detail of [`DesktopTheme`].
///
/// `omarchy-theme-set` stages the new theme, re-points the `current/theme`
/// symlink, and then writes the name here. This file is the last step and the
/// only one that is a plain rewrite, so a single watch on it fires once per
/// theme change — where watching `colors.toml` means watching *through* a
/// symlink that is replaced underneath the watch, which inotify does not
/// follow.
///
/// **inotify, not a poll.** A poll is a timer that is either too slow to feel
/// live or is stat-ing a file several times a second for the lifetime of the
/// window, forever, to catch an event that happens a few times a month. inotify
/// costs one file descriptor and nothing until the write happens. The drop-in
/// hook in `~/.config/omarchy/hooks/theme-set.d/` is the more idiomatic
/// Omarchy route and is worth shipping as an extra, but it needs the user to
/// install a file, so it must never be the mechanism we depend on.
///
/// **The watcher itself is not here**, and deliberately. It needs a thread, a
/// channel and a hop onto the GTK main thread to reach `ThemeManager::reload`
/// — exactly the shape `owlery-gtk`'s `appearance.rs` already has for the
/// appearance portal — and this crate holds no toolkit and no runtime so that
/// the daemon can link it. So the split is the same one `SystemPreference`
/// already makes: the *decision* is here and unit-tested, the plumbing is one
/// handler in the GTK layer, and both end at the single internal "theme
/// changed" event, which is `ThemeManager::reload()`. Because
/// [`DesktopTheme::palette`] re-reads the file every time it is called, that
/// handler has nothing to do but call `reload()`.
#[must_use]
pub fn theme_name_path() -> Option<PathBuf> {
    Some(under(&state_home()?, THEME_NAME_RELATIVE))
}

/// The three keys of `colors.toml` that we read, each optional because the file
/// belongs to somebody else and any of them can be absent or unreadable.
///
/// Conspicuously absent: `color0`–`color15`. We do not parse them, so there is
/// no value in scope that a later edit could route to `danger` by accident.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DesktopColors {
    pub accent: Option<Rgb>,
    pub background: Option<Rgb>,
    pub foreground: Option<Rgb>,
}

impl DesktopColors {
    /// Pull the three keys out of a `colors.toml`.
    ///
    /// **This is not a TOML parser, and that is the decision.** The workspace's
    /// own precedent runs the other way — `roxmltree` reads FileZilla's
    /// `sitemanager.xml` rather than a hand-rolled scanner — so the difference
    /// is worth stating. There, a subtly wrong parse silently loses a user's
    /// saved sites, and XML has entities and nesting that reward a real parser.
    /// Here we want three values, we validate every one of them as `#rrggbb`
    /// before believing it, and anything we fail to understand falls back to a
    /// palette that renders correctly. The worst outcome of a misread is "the
    /// window did not adopt the desktop's beige" — visible immediately and
    /// fixed by switching modes. That is not worth a parser, `serde`,
    /// `winnow` and `indexmap` in a crate that has no dependencies at all.
    ///
    /// It is strict rather than clever, which is what makes that trade safe:
    ///
    /// - A `[table]` header **ends** the read. Everything after it is scoped to
    ///   that table, and a scanner that kept going would happily adopt a
    ///   `background` that belonged to somebody else's section.
    /// - A value must be a quoted `#rrggbb`. `mode = "dark"`, a number, an
    ///   array, a date: all simply not colours, all skipped.
    /// - An unknown key is skipped, so the file can grow without us noticing.
    ///
    /// The one trap worth naming: `#` starts a TOML comment *and* every value
    /// in this file. Stripping comments before splitting the line would eat
    /// every colour in it, which is why the hash is only ever comment when it
    /// is the first thing on the line.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut out = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                break;
            }
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let Some(colour) = quoted_hex(value.trim()) else {
                continue;
            };
            match key.trim() {
                "accent" => out.accent = Some(colour),
                "background" => out.background = Some(colour),
                "foreground" => out.foreground = Some(colour),
                _ => {}
            }
        }
        out
    }

    /// Map the desktop's colours onto Owlery's ten themeable tokens, or `None`
    /// if the file did not give us enough to work with.
    ///
    /// `background` and `foreground` are both required: they are the two ends
    /// of every derivation below, and inventing either would mean showing the
    /// user a palette that is half theirs and half a guess. A missing `accent`
    /// is different and survivable — we fall back to our own lantern amber for
    /// the side of the crossover the ground is on, which is a colour we know
    /// works there.
    ///
    /// Everything that renders as text — the three text tokens and the accent,
    /// which carries the REMOTE tag and the focus ring — is then held to WCAG
    /// AA against the resolved ground. That is *stricter than our own builtin*,
    /// whose `text_lo` measures about 4.1:1, and on purpose: we drew ours and
    /// can look at it, where a stranger's ground is unseen and the failure mode
    /// of trusting it is hint text nobody can read.
    #[must_use]
    pub fn palette(self) -> Option<Palette> {
        let bg = self.background?;
        let fg = self.foreground?;
        let accent = self
            .accent
            .unwrap_or_else(|| Palette::builtin(variant_for(bg)).accent);

        // Grounds: the background stepped toward the text colour. The fractions
        // are our own dark ladder, measured channel by channel
        // and averaged — bg_pane sits 2.5% of the way from bg_window to
        // text_hi, bg_chrome 5.2%, and so on. They are read off our design, not
        // chosen; retuning one to make a particular theme look better by eye
        // breaks the test below, which is the point of having it.
        let raise = |t: f64| mix(bg, fg, t);
        // Dimmed text: the foreground stepped back toward the ground. Our own
        // dark and light tables disagree slightly here (30% and 26% for
        // text_mid), so these are the midpoint of the two rather than either.
        let fade = |t: f64| mix(fg, bg, t);
        let readable = |c: Rgb| ensure_contrast(c, bg, MIN_TEXT_CONTRAST);

        Some(Palette {
            bg_window: bg,
            bg_pane: raise(0.025),
            bg_chrome: raise(0.052),
            bg_raised: raise(0.085),
            border_subtle: raise(0.104),
            border: raise(0.140),
            text_hi: readable(fg),
            text_mid: readable(fade(0.30)),
            text_lo: readable(fade(0.53)),
            accent: readable(accent),
        })
    }
}

/// Which builtin palette a ground belongs beside, by its own luminance.
///
/// Used only for the fallbacks — a missing `accent`, and an unreadable file.
/// The desktop's colours never travel through a [`Variant`]; a theme file is
/// colours, and rounding it to one of our two variants first would throw away
/// the thing the user asked for.
fn variant_for(bg: Rgb) -> Variant {
    if relative_luminance(bg) <= GROUND_CROSSOVER {
        Variant::Dark
    } else {
        Variant::Light
    }
}

/// A quoted TOML string holding exactly `#rrggbb`, or nothing.
///
/// Both quote styles, because TOML has both and a theme author may have used
/// either. No escape handling: there is nothing to escape in six hex digits,
/// and a value that needed escaping is a value we should be refusing anyway.
/// Anything after the closing quote is ignored — that is where a trailing
/// comment lives.
fn quoted_hex(value: &str) -> Option<Rgb> {
    let quote = value.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let body = &value[quote.len_utf8()..];
    let end = body.find(quote)?;
    Rgb::try_from_hex(&body[..end])
}

/// Match the desktop theme: read Omarchy's `colors.toml` on every resolution.
///
/// Holds a path, not a palette. That is what makes the live repaint a one-line
/// handler — the watcher calls `ThemeManager::reload()`, which re-asks this
/// source, which re-reads the file — and it is the [`ThemeSource`] contract
/// besides ("re-read their input rather than cache stale state"). The read is a
/// few hundred bytes and happens once per theme change, not once per frame.
#[derive(Debug, Clone)]
pub struct DesktopTheme {
    path: PathBuf,
    /// What to render when there is no readable theme file. A machine with no
    /// Omarchy is a supported machine: the user picked this mode and must get a
    /// window that works, not one that fails to draw.
    fallback: Variant,
}

impl DesktopTheme {
    /// Read a specific `colors.toml`. Public so tests — and a future settings
    /// control for a non-Omarchy desktop that writes the same file — do not
    /// have to move the user's state home to be exercised.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            fallback: Variant::default(),
        }
    }

    /// The live Omarchy theme. `None` only when there is no state home to look
    /// in at all — a *missing* file is not an error here, it is the ordinary
    /// case on a desktop that is not Omarchy, and it resolves to the fallback.
    #[must_use]
    pub fn current() -> Option<Self> {
        Some(Self::new(colors_path()?))
    }

    /// Which builtin palette to fall back to when the file cannot be read.
    ///
    /// The caller has a better answer than we do — it has already asked the
    /// appearance portal — so it can hand us the desktop's light/dark
    /// preference and a machine with no `colors.toml` still follows the one
    /// signal it does have.
    #[must_use]
    pub fn with_fallback(mut self, fallback: Variant) -> Self {
        self.fallback = fallback;
        self
    }

    /// The path being read, for a caller wiring up a watcher or a diagnostic.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The desktop's palette, or `None` if the file is absent, unreadable, or
    /// does not carry a usable `background` and `foreground`.
    ///
    /// Every one of those is silent. A theme file we cannot read is not a
    /// condition to interrupt somebody's transfer over; the window renders in
    /// the builtin palette, which is the correct-looking outcome, and the
    /// setting is the user's to change.
    #[must_use]
    pub fn read(&self) -> Option<Palette> {
        let text = std::fs::read_to_string(&self.path).ok()?;
        DesktopColors::parse(&text).palette()
    }
}

impl ThemeSource for DesktopTheme {
    fn palette(&self) -> Palette {
        self.read()
            .unwrap_or_else(|| Palette::builtin(self.fallback))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contrast::{contrast_ratio, MIN_SEMANTIC_CONTRAST};
    use crate::palette::Semantic;

    // Fixtures are assembled from `Rgb` values rather than written as text,
    // so `scripts/check-no-literal-hex.sh` stays honest about this file too —
    // a test fixture full of hex is exactly the loophole the check exists to
    // refuse.
    fn colors_toml(pairs: &[(&str, Rgb)]) -> String {
        pairs
            .iter()
            .map(|(k, v)| format!("{k} = \"{}\"\n", v.to_css_hex()))
            .collect()
    }

    /// A unique scratch directory, removed by the test that made it. No
    /// dev-dependency for three tests that need a file on disk.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "owlery-theme-{}-{name}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    // ---- the file is somebody else's, so every read can fail -----------------

    #[test]
    fn a_missing_colors_file_falls_back_instead_of_failing() {
        // The ordinary case on any desktop that is not Omarchy. Picking this
        // mode there must give a window that renders, not one that does not:
        // the user asked to match the desktop, and "there is nothing to match"
        // is an answer, not an error.
        let source = DesktopTheme::new("/nonexistent/owlery/colors.toml");
        assert_eq!(source.read(), None);
        assert_eq!(source.palette(), Palette::builtin(Variant::Dark));
        assert_eq!(
            source.with_fallback(Variant::Light).palette(),
            Palette::builtin(Variant::Light),
            "and the caller's own light/dark answer is the better fallback"
        );
    }

    #[test]
    fn a_path_that_is_not_a_file_falls_back_too() {
        // `read_to_string` on a directory is an error, not an empty string.
        // Reached in the wild by a half-installed theme, where `current/theme`
        // is a directory with no colors.toml in it.
        let dir = scratch("directory-not-file");
        assert_eq!(DesktopTheme::new(&dir).read(), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_file_without_a_ground_and_a_text_colour_is_not_enough_to_theme_with() {
        // Half a palette would be half ours and half theirs, which is a look
        // nobody chose. Accent alone is not a theme.
        let only_accent = colors_toml(&[("accent", Rgb::new(0xbd, 0xa0, 0x7f))]);
        assert_eq!(DesktopColors::parse(&only_accent).palette(), None);

        let no_foreground = colors_toml(&[("background", Rgb::new(0x29, 0x2b, 0x31))]);
        assert_eq!(DesktopColors::parse(&no_foreground).palette(), None);
    }

    #[test]
    fn a_malformed_value_is_dropped_and_the_rest_of_the_file_still_reads() {
        // A hand-edited theme file, which is a thing people do. One bad line
        // must not cost the other two — and must not panic, which is what
        // `Rgb::from_hex` would have done.
        let bg = Rgb::new(0x29, 0x2b, 0x31);
        let fg = Rgb::new(0xd6, 0xd1, 0xc9);
        let text = format!(
            "accent = \"not a colour\"\n\
             mode = \"dark\"\n\
             cursor = 42\n\
             {}",
            colors_toml(&[("background", bg), ("foreground", fg)])
        );
        let parsed = DesktopColors::parse(&text);
        assert_eq!(parsed.accent, None, "an unreadable accent is no accent");
        assert_eq!(parsed.background, Some(bg));
        assert_eq!(parsed.foreground, Some(fg));

        // And it still yields a palette: the accent falls back to our own.
        let palette = parsed
            .palette()
            .expect("background and foreground are there");
        assert_eq!(palette.bg_window, bg);
        assert_eq!(
            palette.accent,
            ensure_contrast(
                Palette::builtin(Variant::Dark).accent,
                bg,
                MIN_TEXT_CONTRAST
            ),
        );
    }

    #[test]
    fn a_hash_is_only_a_comment_when_it_starts_the_line() {
        // The trap this parser exists to not fall into: `#` opens a TOML
        // comment *and* every value in the file. Stripping comments first
        // would eat every colour there is.
        let bg = Rgb::new(0x1e, 0x14, 0x11);
        let fg = Rgb::new(0xbd, 0xb0, 0x9d);
        let text = format!(
            "# Primary colors\n\
             \n\
             {}   # the ground\n\
             {}",
            colors_toml(&[("background", bg)]).trim_end(),
            colors_toml(&[("foreground", fg)])
        );
        let parsed = DesktopColors::parse(&text);
        assert_eq!(parsed.background, Some(bg));
        assert_eq!(
            parsed.foreground,
            Some(fg),
            "a trailing comment is not a value"
        );
    }

    #[test]
    fn a_table_header_ends_the_top_level() {
        // Nothing in Omarchy writes tables today, but a scanner that ignored
        // them would adopt a `background` scoped to somebody else's section as
        // though it were the theme's. Stopping is the conservative reading:
        // worst case we fall back.
        let real = Rgb::new(0x29, 0x2b, 0x31);
        let impostor = Rgb::new(0xee, 0xee, 0xee);
        let text = format!(
            "{}[some.future.table]\n{}",
            colors_toml(&[
                ("background", real),
                ("foreground", Rgb::new(0xd6, 0xd1, 0xc9)),
            ]),
            colors_toml(&[("background", impostor)]),
        );
        assert_eq!(DesktopColors::parse(&text).background, Some(real));
    }

    #[test]
    fn both_quote_styles_and_either_case_of_hex_are_read() {
        // Themes on the machine measured use lowercase and uppercase both;
        // TOML allows either quote. Neither is a decision anyone made.
        let upper = String::from("background = \"#") + "0D0D0D\"\n";
        let literal = String::from("foreground = '#") + "eeeeee'\n";
        let parsed = DesktopColors::parse(&(upper + &literal));
        assert_eq!(parsed.background, Some(Rgb::new(0x0d, 0x0d, 0x0d)));
        assert_eq!(parsed.foreground, Some(Rgb::new(0xee, 0xee, 0xee)));
    }

    // ---- the derivation ------------------------------------------------------

    #[test]
    fn the_derived_ladder_reproduces_our_own_dark_palette() {
        // The fractions are not invented: our hand-drawn dark
        // table *is* "step the ground toward the text". Feeding our own two
        // ends back in must therefore land on our own tokens. This is what
        // notices if somebody retunes a fraction to fix one theme by eye.
        let ours = Palette::builtin(Variant::Dark);
        let derived = DesktopColors {
            accent: Some(ours.accent),
            background: Some(ours.bg_window),
            foreground: Some(ours.text_hi),
        }
        .palette()
        .expect("both ends given");

        // Five units per channel: the residual is the design warming as it
        // lightens, which one linear ramp cannot follow. Tight enough that a
        // fraction changed by eye fails here.
        let close = |a: Rgb, b: Rgb, name: &str| {
            let d = |x: u8, y: u8| i32::from(x).abs_diff(i32::from(y));
            assert!(
                d(a.r, b.r) <= 5 && d(a.g, b.g) <= 5 && d(a.b, b.b) <= 5,
                "{name}: derived {} vs ours {}",
                a.to_css_hex(),
                b.to_css_hex()
            );
        };
        close(derived.bg_window, ours.bg_window, "bg_window");
        close(derived.bg_pane, ours.bg_pane, "bg_pane");
        close(derived.bg_chrome, ours.bg_chrome, "bg_chrome");
        close(derived.bg_raised, ours.bg_raised, "bg_raised");
        close(derived.border_subtle, ours.border_subtle, "border_subtle");
        close(derived.border, ours.border, "border");
        close(derived.text_hi, ours.text_hi, "text_hi");
        close(derived.text_mid, ours.text_mid, "text_mid");
        close(derived.accent, ours.accent, "accent");
        // text_lo is the one exception, and it is the contrast floor doing its
        // job: our own hint colour measures about 4.1:1, below AA. We keep it
        // because we drew it and can see it; a stranger's does not get that
        // benefit of the doubt.
        assert!(contrast_ratio(derived.text_lo, ours.bg_window) >= MIN_TEXT_CONTRAST);
    }

    #[test]
    fn the_ladder_needs_no_light_dark_branch() {
        // "Toward the text" already points the right way on either ground, so
        // a light theme raises by getting darker. The rule is stated once,
        // which is the only reason it cannot disagree with itself.
        let bg = Rgb::new(0xf5, 0xe6, 0xd3); // a real light Omarchy ground
        let fg = Rgb::new(0x22, 0x22, 0x22);
        let p = DesktopColors {
            accent: None,
            background: Some(bg),
            foreground: Some(fg),
        }
        .palette()
        .expect("both ends given");
        assert!(relative_luminance(p.bg_pane) < relative_luminance(p.bg_window));
        assert!(relative_luminance(p.border) < relative_luminance(p.bg_raised));
        assert_eq!(p.bg_window, bg, "the ground is theirs, verbatim");
    }

    #[test]
    fn text_and_accent_clear_aa_on_a_theme_that_does_not() {
        // A real theme: a near-black ground and an accent so dark
        // it is nearly invisible on it. Untouched, the REMOTE tag and the focus
        // ring would be unreadable. Contrast is asserted, not assumed — the
        // same rule as for the semantic pair, applied to the tokens the
        // desktop is allowed to choose.
        let bg = Rgb::new(0x1e, 0x14, 0x11);
        let p = DesktopColors {
            accent: Some(Rgb::new(0x4d, 0x3a, 0x2b)),
            background: Some(bg),
            foreground: Some(Rgb::new(0xbd, 0xb0, 0x9d)),
        }
        .palette()
        .expect("both ends given");
        for (name, c) in [
            ("text_hi", p.text_hi),
            ("text_mid", p.text_mid),
            ("text_lo", p.text_lo),
            ("accent", p.accent),
        ] {
            assert!(
                contrast_ratio(c, p.bg_window) >= MIN_TEXT_CONTRAST,
                "{name} at {:.2}:1",
                contrast_ratio(c, p.bg_window)
            );
        }
    }

    #[test]
    fn a_theme_whose_two_ends_are_the_same_colour_still_renders() {
        // Degenerate but reachable — a truncated write, or a theme author's
        // placeholder. Every derived token collapses onto the ground, so the
        // contrast floor is the only thing standing between the user and a
        // window with no visible text at all.
        let flat = Rgb::new(0x30, 0x30, 0x30);
        let p = DesktopColors {
            accent: None,
            background: Some(flat),
            foreground: Some(flat),
        }
        .palette()
        .expect("both ends given");
        assert!(contrast_ratio(p.text_hi, p.bg_window) >= MIN_TEXT_CONTRAST);
    }

    // ---- the invariant this module is most able to break ---------------------

    #[test]
    fn the_desktops_colours_never_reach_the_semantic_pair() {
        // The safety constraint, and the reason `color1`/`color2` are not even
        // parsed. One real theme has color1 a near-black maroon and
        // color2 a *red*: a literal mapping would paint "verified host
        // key" and "connected" in the colour of alarm. It cannot happen — the
        // only road to a `Semantic` is `for_background`, which takes a ground
        // and nothing else, and starts from our own red and green.
        let bg = Rgb::new(0x1e, 0x14, 0x11);
        let themed = DesktopColors {
            accent: Some(Rgb::new(0x4d, 0x3a, 0x2b)),
            background: Some(bg),
            foreground: Some(Rgb::new(0xbd, 0xb0, 0x9d)),
        }
        .palette()
        .expect("both ends given");

        let from_desktop = Semantic::for_background(themed.bg_window);
        let from_nowhere = Semantic::for_background(bg);
        assert_eq!(
            from_desktop, from_nowhere,
            "the pair depends on the ground and on nothing else in the file"
        );
        // Still red, still green, whatever the theme wanted.
        assert!(from_desktop.danger().r > from_desktop.danger().g);
        assert!(from_desktop.ok().g > from_desktop.ok().r);
        assert!(contrast_ratio(from_desktop.danger(), bg) >= MIN_SEMANTIC_CONTRAST);
        assert!(contrast_ratio(from_desktop.ok(), bg) >= MIN_SEMANTIC_CONTRAST);
    }

    #[test]
    fn a_pastel_theme_cannot_soften_the_alarm() {
        // The same constraint, stated the other way round: a
        // washed-out theme must not be able to turn the host-key alarm into
        // something reassuring. Its ground may lighten our red; it cannot make
        // it pink, and the ratio holds either way.
        let bg = Rgb::new(0xf5, 0xe6, 0xd3);
        let s = Semantic::for_background(bg);
        assert!(contrast_ratio(s.danger(), bg) >= MIN_SEMANTIC_CONTRAST);
        assert!(s.danger().r > s.danger().g && s.danger().r > s.danger().b);
    }

    // ---- re-reading, which is what makes the live repaint a one-liner --------

    #[test]
    fn the_source_re_reads_the_file_so_a_repaint_is_just_reload() {
        // The `ThemeSource` contract, and the whole design of the watcher: the
        // handler on `theme.name` has nothing to do but call
        // `ThemeManager::reload()`. If this source cached, that handler would
        // have to know how to rebuild it, and the change path and the startup
        // path would be two different pieces of code.
        let dir = scratch("re-read");
        let path = dir.join("colors.toml");
        let first = Rgb::new(0x29, 0x2b, 0x31);
        let second = Rgb::new(0x0e, 0x09, 0x1d);
        let fg = Rgb::new(0xd6, 0xd1, 0xc9);

        std::fs::write(
            &path,
            colors_toml(&[("background", first), ("foreground", fg)]),
        )
        .expect("write");
        let source = DesktopTheme::new(&path);
        assert_eq!(source.palette().bg_window, first);

        std::fs::write(
            &path,
            colors_toml(&[("background", second), ("foreground", fg)]),
        )
        .expect("rewrite");
        assert_eq!(
            source.palette().bg_window,
            second,
            "the source must re-read, not cache — reload() only calls palette() again"
        );

        // And a theme swapped for a broken one falls back rather than keeping
        // the old colours, which would be a window claiming to match a theme
        // that is no longer set.
        std::fs::write(&path, "nonsense").expect("rewrite");
        assert_eq!(source.palette(), Palette::builtin(Variant::Dark));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_watched_file_is_the_name_and_it_sits_beside_the_symlink() {
        // `current/theme` is a symlink that theme-set re-points, and inotify
        // does not follow one — a watch on colors.toml would fire once and then
        // be watching the *old* theme's file for ever. `theme.name` is a plain
        // rewrite one level up, and the last step of a theme change. This is
        // what notices if somebody tidies the two constants into one directory.
        let state = Path::new("/state");
        let colors = under(state, COLORS_RELATIVE);
        let name = under(state, THEME_NAME_RELATIVE);
        assert_eq!(
            name.parent(),
            colors.parent().and_then(Path::parent),
            "theme.name sits beside the symlink, not inside the theme it points at"
        );
        assert!(name.ends_with("theme.name"));
        assert!(colors.ends_with("colors.toml"));
    }

    // Compile-time proof it is a drop-in third source: the manager holds a
    // `Box<dyn ThemeSource>`, so switching modes is `set_source`.
    #[test]
    fn desktop_theme_is_a_theme_source_like_the_other_two() {
        let sources: Vec<Box<dyn ThemeSource>> = vec![
            Box::new(crate::source::Builtin::default()),
            Box::new(DesktopTheme::new("/nonexistent/colors.toml")),
        ];
        for s in &sources {
            // Every source resolves to something renderable, always.
            assert!(!crate::css::stylesheet(&s.palette()).is_empty());
        }
    }
}
