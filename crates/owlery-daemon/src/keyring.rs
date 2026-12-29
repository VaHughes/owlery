// SPDX-License-Identifier: GPL-3.0-or-later

//! Storing a password where the desktop already stores passwords.
//!
//! The Secret Service D-Bus API — `org.freedesktop.secrets`, implemented by
//! gnome-keyring, KWallet and others. Reached over the same bus the daemon
//! already speaks, so this adds no C library and no second async runtime, and
//! the session is encrypted so secrets do not cross the bus in the clear.
//!
//! **Nothing is stored unless the user ticks a box.** Owlery's default is not to
//! save. A client people trust with their servers does not get to store a password
//! because it was convenient.
//!
//! Failure here is never fatal. A locked keyring, a desktop with no Secret
//! Service, a user who declines the unlock prompt — all of them mean "we did not
//! save it", and the in-memory cache still carries the session. Refusing to
//! connect because a *convenience* failed would be the wrong trade.

use std::collections::HashMap;

use secret_service::{Collection, EncryptionType, SecretService};

/// Marks an item as ours, so a search never returns somebody else's password.
const APP_ATTR: (&str, &str) = ("application", "owlery");
/// The host an item is for.
const HOST_KEY: &str = "host";
/// What the keyring's own UI shows in its list.
const CONTENT_TYPE: &str = "text/plain";

fn attributes(tag: &str) -> HashMap<&str, &str> {
    HashMap::from([APP_ATTR, (HOST_KEY, tag)])
}

/// Service activation/session negotiation must not strand a transfer when the
/// desktop keyring is absent or unresponsive. User unlock prompts happen later
/// and deliberately keep their own lifetime.
async fn connect() -> Result<SecretService<'static>, String> {
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        SecretService::connect(EncryptionType::Dh),
    )
    .await
    .map_err(|_| "the keyring did not respond within five seconds".to_string())?
    .map_err(|e| format!("no keyring available: {e}"))
}

/// Find a stored secret for `tag`.
///
/// `None` covers every kind of "no": nothing stored, no Secret Service running,
/// a collection the user declined to unlock. The caller's next step is the same
/// in all of them — ask the human — so distinguishing them here would only give
/// the caller a decision it does not need to make.
pub async fn lookup(tag: &str) -> Option<String> {
    let service = connect().await.ok()?;
    let items = service.search_items(attributes(tag)).await.ok()?;
    // `unlocked` first: using it avoids a prompt the user may not expect at a
    // moment they did not initiate.
    let item = items
        .unlocked
        .into_iter()
        .next()
        .or_else(|| items.locked.into_iter().next())?;
    if item.is_locked().await.ok()? {
        item.unlock().await.ok()?;
    }
    let secret = item.get_secret().await.ok()?;
    String::from_utf8(secret).ok()
}

/// Store `secret` for `tag`, replacing anything already there.
///
/// Replacing rather than accumulating: two passwords for one host is a state
/// with no meaning, and a stale one that sometimes wins is worse than none.
pub async fn store(tag: &str, secret: &str) -> Result<(), String> {
    let service = connect().await?;
    let collection = default_collection(&service).await?;
    collection
        .create_item(
            &format!("Owlery — {tag}"),
            attributes(tag),
            secret.as_bytes(),
            true,
            CONTENT_TYPE,
        )
        .await
        .map_err(|e| format!("the keyring refused to store it: {e}"))?;
    Ok(())
}

/// Remove any stored secret for `tag`. Returns whether there was one.
pub async fn forget(tag: &str) -> bool {
    let Ok(service) = connect().await else {
        return false;
    };
    let Ok(items) = service.search_items(attributes(tag)).await else {
        return false;
    };
    let mut removed = false;
    for item in items.unlocked.into_iter().chain(items.locked) {
        if item.delete().await.is_ok() {
            removed = true;
        }
    }
    removed
}

/// The default collection, unlocked.
///
/// Unlocking may put the desktop's own passphrase dialog on screen, which is
/// correct: it is the keyring's secret to guard, and Owlery has no business
/// asking for that one.
async fn default_collection<'a>(service: &'a SecretService<'a>) -> Result<Collection<'a>, String> {
    let collection = service
        .get_default_collection()
        .await
        .map_err(|e| format!("no default keyring: {e}"))?;
    if collection.is_locked().await.unwrap_or(false) {
        collection
            .unlock()
            .await
            .map_err(|e| format!("the keyring stayed locked: {e}"))?;
    }
    Ok(collection)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Skips with a reason unless a running Secret Service has an unlocked
    /// default collection. Tests must not start desktop services or prompt.
    async fn available() -> bool {
        // Never auto-activate a desktop keyring on a private test bus, or wait
        // for an unlock dialog nobody can answer in CI.
        let probe = async {
            let connection = zbus::Connection::session().await.ok()?;
            let bus = zbus::fdo::DBusProxy::new(&connection).await.ok()?;
            if !bus
                .name_has_owner("org.freedesktop.secrets".try_into().ok()?)
                .await
                .ok()?
            {
                return None;
            }
            let service = connect().await.ok()?;
            let collection = service.get_default_collection().await.ok()?;
            if collection.is_locked().await.ok()? {
                return None;
            }
            Some(())
        };
        if matches!(
            tokio::time::timeout(std::time::Duration::from_secs(5), probe).await,
            Ok(Some(()))
        ) {
            true
        } else {
            eprintln!("SKIP: no running, unlocked default Secret Service collection");
            false
        }
    }

    /// A host name no real config would use, so a failed run cannot leave
    /// anything a person would mistake for their own password.
    ///
    /// Per-test, not shared: these run concurrently against one real keyring,
    /// and a shared name means one test's cleanup is another's missing item.
    /// The first version shared a constant and passed or failed depending on
    /// which finished first.
    fn tag(test: &str) -> String {
        format!("owlery-selftest-{test}.invalid")
    }

    #[tokio::test]
    async fn a_stored_secret_comes_back_and_can_be_removed() {
        if !available().await {
            return;
        }
        let tag = tag("roundtrip");
        // Clean slate even if a previous run died half-way.
        forget(&tag).await;

        assert_eq!(lookup(&tag).await, None, "nothing should be stored yet");
        store(&tag, "hunter2").await.expect("store");
        assert_eq!(lookup(&tag).await.as_deref(), Some("hunter2"));

        // Replacing, not accumulating: two passwords for one host is a state
        // with no meaning.
        store(&tag, "hunter3").await.expect("replace");
        assert_eq!(lookup(&tag).await.as_deref(), Some("hunter3"));

        assert!(forget(&tag).await);
        assert_eq!(lookup(&tag).await, None, "and it is really gone");
        assert!(!forget(&tag).await, "nothing left to remove");
    }

    #[tokio::test]
    async fn hosts_do_not_see_each_others_secrets() {
        if !available().await {
            return;
        }
        let (mine, other) = (tag("isolation-a"), tag("isolation-b"));
        forget(&mine).await;
        forget(&other).await;

        store(&mine, "one").await.expect("store");
        assert_eq!(
            lookup(&other).await,
            None,
            "a different host, a different item"
        );

        forget(&mine).await;
        forget(&other).await;
    }
}
