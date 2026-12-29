// SPDX-License-Identifier: GPL-3.0-or-later

//! Asking the desktop whether it wants light or dark.
//!
//! **`GtkSettings::gtk-application-prefer-dark-theme` is not this signal**, and
//! that cost a release's worth of the theme being wrong. It is a hint an
//! *application* sets to ask GTK for a dark variant; nothing on the desktop
//! writes it. Owlery watched it, so in "match the desktop" mode it read `false`
//! for ever and came up light on every machine — measured on a desktop
//! reporting `color-scheme = 1` with `gtk-theme-name = Adwaita-dark`, where GTK
//! still answered `false`.
//!
//! The real signal is the freedesktop **appearance portal**:
//! `org.freedesktop.portal.Settings.Read("org.freedesktop.appearance",
//! "color-scheme")`, which answers `0` no preference, `1` prefers dark, `2`
//! prefers light — the tri-state a boolean cannot carry, and the reason
//! [`ColorScheme`] has three members.
//!
//! This module is plumbing only. What each answer *means* is decided in
//! `owlery_theme::ColorScheme` and unit-tested there, so the rule "no
//! preference means dark, because the design is dark-first" is not buried in a
//! D-Bus callback.

use owlery_theme::ColorScheme;
use tokio::runtime::Handle;
use zbus::{OwnedVariant, Variant};

/// How long to wait for the portal before drawing the first window.
///
/// Blocking at all is deliberate: the alternative is drawing light and
/// repainting dark a moment later, and a window that changes colour after it
/// appears looks broken in a way that a fifth of a second of nothing does not.
/// Bounded because a portal that never answers must not be able to stop the
/// application starting — a desktop with no portal is a supported desktop.
const STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(400);

#[zbus::proxy(
    interface = "org.freedesktop.portal.Settings",
    default_service = "org.freedesktop.portal.Desktop",
    default_path = "/org/freedesktop/portal/desktop"
)]
trait PortalSettings {
    fn read(&self, namespace: &str, key: &str) -> zbus::Result<OwnedVariant>;

    #[zbus(signal)]
    fn setting_changed(&self, namespace: &str, key: &str, value: Variant<'_>) -> zbus::Result<()>;
}

const NAMESPACE: &str = "org.freedesktop.appearance";
const KEY: &str = "color-scheme";

/// Dig the number out of however many layers of variant it arrived in.
///
/// `Read` is specified to return `v`, and portal implementations differ on
/// whether the value inside is itself boxed — the reference one answers this
/// key as a variant containing a variant containing a `u32`. Unwrapping a fixed
/// number of layers works against whichever one was tested and silently reads
/// nothing against the other, so this follows the nesting instead of counting
/// it.
///
/// Also accepts the unsigned types other than `u32`: the spec says `u`, but a
/// value that arrived as some other width is still a number the desktop meant,
/// and refusing it would mean falling back to a guess over a type detail.
fn scheme_of(value: &Variant<'_>) -> Option<ColorScheme> {
    match value {
        Variant::U32(n) => Some(ColorScheme::from_portal(*n)),
        Variant::U8(n) => Some(ColorScheme::from_portal(u32::from(*n))),
        Variant::U16(n) => Some(ColorScheme::from_portal(u32::from(*n))),
        Variant::U64(n) => Some(ColorScheme::from_portal(
            u32::try_from(*n).unwrap_or(u32::MAX),
        )),
        Variant::Variant(inner) => scheme_of(inner),
        // Anything else is the portal answering a shape we do not understand.
        // "It did not tell us" is the honest reading, and it is a distinct
        // answer from either side.
        _ => None,
    }
}

/// Ask the portal what the desktop wants, once, at startup.
///
/// `None` when there is no portal, it does not know the key, or it did not
/// answer in time — all of which are ordinary and none of which are an error
/// worth showing a user. The caller falls back to [`from_gtk_theme_name`].
pub fn read(rt: &Handle) -> Option<ColorScheme> {
    rt.block_on(async {
        let read = async {
            let conn = crate::bus::session().await.ok()?;
            let portal = PortalSettingsProxy::new(&conn).await.ok()?;
            let value = portal.read(NAMESPACE, KEY).await.ok()?;
            scheme_of(&value)
        };
        match tokio::time::timeout(STARTUP_TIMEOUT, read).await {
            Ok(scheme) => scheme,
            Err(_) => {
                tracing::warn!(
                    "the appearance portal did not answer in {STARTUP_TIMEOUT:?} — \
                     falling back to the GTK theme name"
                );
                None
            }
        }
    })
}

/// Watch for the desktop changing its mind, calling `changed` on the GTK thread.
///
/// Two threads, as everywhere else in this crate: zbus runs on the tokio
/// runtime and GTK owns the main thread, so the signal crosses on a channel a
/// `glib` local future drains.
pub fn watch(rt: &Handle, changed: impl Fn(ColorScheme) + 'static) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    rt.spawn(async move {
        let Ok(conn) = crate::bus::session().await else {
            return;
        };
        let Ok(portal) = PortalSettingsProxy::new(&conn).await else {
            return;
        };
        let Ok(mut changes) = portal.receive_setting_changed().await else {
            tracing::warn!("could not watch the appearance portal; the theme will not follow");
            return;
        };
        use futures::StreamExt as _;
        while let Some(signal) = changes.next().await {
            let Ok(args) = signal.args() else { continue };
            // The portal broadcasts every setting in every namespace, so most
            // of what arrives here is somebody else's business.
            if args.namespace() != &NAMESPACE || args.key() != &KEY {
                continue;
            }
            let Some(scheme) = scheme_of(args.value()) else {
                continue;
            };
            // The receiver is gone: the window closed. Stop rather than keep a
            // live bus match rule for nobody.
            if tx.send(scheme).is_err() {
                return;
            }
        }
    });

    gtk4::glib::spawn_future_local(async move {
        while let Some(scheme) = rx.recv().await {
            changed(scheme);
        }
    });
}

/// The fallback, for a desktop with no portal.
///
/// GTK's `gtk-theme-name` is a much weaker signal — it is the name of a widget
/// theme, not a statement of preference — but a name ending in `-dark` is one
/// somebody chose on purpose, and it is the only thing left when the portal is
/// absent. Read once at startup and not watched: a machine with no portal is
/// unlikely to be switching appearance live, and a second watcher for that case
/// would be code exercised by nobody.
///
/// A name with no `dark` in it is reported as *light* rather than as no
/// preference. That is the one place this differs from the portal, and
/// deliberately: unlike the portal's `0`, there is always a theme name, so a
/// name that is not dark is weak evidence of light rather than an absence of
/// evidence.
#[must_use]
pub fn from_gtk_theme_name(name: Option<&str>) -> ColorScheme {
    match name {
        Some(name) if name.to_ascii_lowercase().contains("dark") => ColorScheme::PrefersDark,
        Some(_) => ColorScheme::PrefersLight,
        None => ColorScheme::NoPreference,
    }
}

/// Repaint when the desktop's *theme* changes, not just its light/dark preference.
///
/// The sibling of [`watch`] and deliberately in the same file: there
/// should be one internal "theme changed" event, and two watchers living in two places
/// is how they come to disagree about which one repaints. Both end in the same
/// call, and neither knows anything about colours.
///
/// Omarchy swaps `~/.local/state/omarchy/current/theme` to a new directory and
/// writes the name to `theme.name` beside it, so the name file changing is the
/// signal.
///
/// `gio::FileMonitor` rather than an `inotify` crate: GIO is already here
/// through gtk4, it *is* inotify underneath on Linux, and it delivers on the
/// GTK main loop — so there is no thread, no channel and no hop to arrange, and
/// no dependency added to reach a syscall we already link.
///
/// The monitor is leaked on purpose. It lives exactly as long as the process,
/// and the alternative — parking it on some widget — would tie "does the theme
/// follow the desktop" to the lifetime of whatever widget happened to be handy.
///
/// Returns whether watching started, so a caller can say the theme will not
/// follow rather than leaving the user to wonder.
pub fn watch_desktop_theme(changed: impl Fn() + 'static) -> bool {
    use gtk4::gio;
    use gtk4::prelude::{FileExt as _, FileMonitorExt as _};

    let Some(name_file) = owlery_theme::desktop::theme_name_path() else {
        return false;
    };
    let file = gio::File::for_path(&name_file);
    let Ok(monitor) = file.monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE) else {
        tracing::warn!(
            path = %name_file.display(),
            "could not watch the desktop theme; it will not follow until restart"
        );
        return false;
    };
    monitor.connect_changed(move |_, _, _, event| {
        // A theme swap is a *replacement* of the name file, not an edit, so the
        // interesting events are the ones that arrive when a rename lands on
        // top of it. Repainting on `CHANGED` alone misses the swap entirely;
        // repainting on every event repaints several times per swap, which is
        // cheap — one `@define-color` block and one provider reload — and much
        // better than missing it.
        if matches!(
            event,
            gio::FileMonitorEvent::Changed
                | gio::FileMonitorEvent::ChangesDoneHint
                | gio::FileMonitorEvent::Created
                | gio::FileMonitorEvent::MovedIn
                | gio::FileMonitorEvent::Renamed
        ) {
            changed();
        }
    });
    // See above: outlives every widget, on purpose.
    std::mem::forget(monitor);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_number_is_found_however_deeply_it_is_boxed() {
        // `Read` returns `v`, and implementations differ on whether the value
        // inside is boxed again — the reference portal answers this key as a
        // variant in a variant. Unwrapping a fixed number of layers works
        // against whichever one was tested and silently reads nothing against
        // the other.
        assert_eq!(
            scheme_of(&Variant::U32(1)),
            Some(ColorScheme::PrefersDark),
            "bare"
        );
        let boxed = Variant::Variant(Box::new(Variant::U32(1)));
        assert_eq!(scheme_of(&boxed), Some(ColorScheme::PrefersDark), "once");
        let twice = Variant::Variant(Box::new(Variant::Variant(Box::new(Variant::U32(2)))));
        assert_eq!(scheme_of(&twice), Some(ColorScheme::PrefersLight), "twice");
    }

    #[test]
    fn a_shape_we_do_not_understand_is_not_a_guess() {
        // Distinct from both sides: the caller falls back rather than picking
        // one, because picking one is how a desktop that asked for dark gets
        // light without anything having said so.
        assert_eq!(scheme_of(&Variant::from("dark")), None);
        assert_eq!(scheme_of(&Variant::Bool(true)), None);
    }

    #[test]
    fn the_portals_own_numbering_reaches_the_theme_crate_unchanged() {
        assert_eq!(scheme_of(&Variant::U32(0)), Some(ColorScheme::NoPreference));
        assert_eq!(scheme_of(&Variant::U32(1)), Some(ColorScheme::PrefersDark));
        assert_eq!(scheme_of(&Variant::U32(2)), Some(ColorScheme::PrefersLight));
        assert_eq!(
            scheme_of(&Variant::U32(99)),
            Some(ColorScheme::NoPreference),
            "an unknown member is not an unknown shape — the portal answered, \
             we just do not know that answer"
        );
    }

    #[test]
    fn a_theme_name_is_read_only_for_the_word_dark() {
        assert_eq!(
            from_gtk_theme_name(Some("Adwaita-dark")),
            ColorScheme::PrefersDark
        );
        assert_eq!(
            from_gtk_theme_name(Some("Breeze-Dark")),
            ColorScheme::PrefersDark,
            "case is not a decision anyone made"
        );
        assert_eq!(
            from_gtk_theme_name(Some("Adwaita")),
            ColorScheme::PrefersLight
        );
        assert_eq!(from_gtk_theme_name(None), ColorScheme::NoPreference);
    }
}
