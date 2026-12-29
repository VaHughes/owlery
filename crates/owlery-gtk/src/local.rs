// SPDX-License-Identifier: GPL-3.0-or-later

//! The local half of a dual-pane window.
//!
//! Deliberately shaped like the remote half: it produces the same
//! [`Entry`] values that `owlery-transport` produces, sorted by the same
//! [`listing_order`], so [`crate::browse_view`] renders both panes and neither
//! side grows its own idea of what a directory looks like. The design's promise
//! that the two panes are peers is only cheap to keep if they are peers in the
//! code as well.
//!
//! Filesystem work is synchronous and blocking, so it runs on the runtime's
//! blocking pool rather than on the GTK thread — a home directory on a sleeping
//! spinning disk, or an automounted NFS share, will stall for seconds, and a
//! frozen window is exactly the failure this app is positioned against.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use owlery_transport::{listing_order, Entry};

use crate::measure::{Halt, Tally, Watch};
use crate::transfer_plan::Found;

/// List `dir`, in the order every pane in the app uses.
///
/// The same listing feeds mirror and delete plans. Skipping an entry, or
/// replacing invalid bytes with U+FFFD, could delete a different file.
pub fn list_dir(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name().into_string().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "A filename is not valid UTF-8. Rename it before using this folder.",
            )
        })?;
        if owlery_daemon::engine::is_transfer_staging(&name) {
            continue;
        }

        // Opening a directory link explicitly is fine. Walks recheck each
        // name without following links, including the selected top level.
        let metadata = item.metadata()?;
        let meta = if metadata.is_symlink() {
            fs::metadata(item.path()).unwrap_or(metadata)
        } else {
            metadata
        };

        entries.push(Entry {
            name,
            len: meta.len(),
            is_dir: meta.is_dir(),
            mode: Some(mode_of(&meta)),
            modified: modified_secs(&meta),
        });
    }
    entries.sort_by(listing_order);
    Ok(entries)
}

/// The local half of what [`crate::compare`] compares.
///
/// Truncated to whole seconds on the way out, because that is all SFTP v3
/// carries: keeping the nanoseconds here would mean every local file looked
/// fractionally newer than the remote copy it was byte-for-byte identical to,
/// and the comparison would be reporting our own precision rather than a
/// difference. A time we cannot read is `None` — the same "we were not told"
/// the remote side reports, rather than the epoch, which would read as 1970.
#[cfg(unix)]
pub(crate) fn modified_secs(meta: &fs::Metadata) -> Option<i64> {
    use std::time::SystemTime;
    match meta.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_secs()).ok(),
        // Before 1970 is rare and real — restored archives and unpacked tarballs
        // carry such dates — so it is a negative second count, not a failure.
        Err(before) => i64::try_from(before.duration().as_secs()).ok().map(|s| -s),
    }
}

#[cfg(unix)]
fn mode_of(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt as _;
    meta.mode()
}

/// Resolve `path` the way the remote side's `realpath` does.
///
/// The same contract, so the two panes can be driven by the same code: an
/// absolute path, with `..` and symlinks resolved. Unlike SFTP's REALPATH this
/// *does* require the path to exist — `canonicalize` is a syscall on a real
/// filesystem — which is a difference worth knowing rather than papering over,
/// because it means a local pane fails earlier and more clearly than a remote
/// one for the same mistake.
pub fn realpath(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    if path.to_str().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "This path is not valid UTF-8. Rename it before using this folder.",
        ));
    }
    Ok(path)
}

/// A complete list or a refusal. Copy, move, mirror and delete all use this
/// result, so a partial tree is never safe to treat as a complete one.
pub fn walk(
    root: &Path,
    names: &[String],
    max_entries: usize,
    max_depth: usize,
) -> Result<Vec<Found>, String> {
    let mut found = Vec::new();
    let halt = walk_into(
        root,
        names,
        max_entries,
        max_depth,
        &mut Watch::none(),
        &mut |f| found.push(f.clone()),
    );
    halt.map_or(Ok(found), |reason| Err(reason.reason()))
}

/// The walk itself: everything under `names`, handed to `sink` as it is found.
///
/// A sink rather than a returned list, so that measuring a folder — which only
/// wants the count — does not hold fifty thousand `Found`s for the privilege
/// of adding them up. `watch` is consulted once per directory: that is where
/// the time goes, and a stop that waited for the next file would wait a
/// listing longer than it needed to. Returns why it stopped early, or `None`
/// when it saw everything.
pub fn walk_into(
    root: &Path,
    names: &[String],
    max_entries: usize,
    max_depth: usize,
    watch: &mut Watch,
    sink: &mut (dyn FnMut(&Found) + Send),
) -> Option<Halt> {
    if names.iter().any(|name| {
        !owlery_transport::is_entry_name(name) || owlery_daemon::engine::is_transfer_staging(name)
    }) {
        return Some(Halt::Incomplete(
            "Invalid selection. Choose files in one folder.".into(),
        ));
    }
    let mut seen = 0usize;
    let mut tally = Tally::default();
    let mut visited = HashSet::new();
    let mut pending: Vec<(String, usize)> = names.iter().rev().map(|n| (n.clone(), 0)).collect();

    while let Some((rel, depth)) = pending.pop() {
        if seen >= max_entries {
            return Some(Halt::TooMany(max_entries));
        }
        if watch.stopped() {
            return Some(Halt::Stopped);
        }
        let abs = root.join(&rel);
        let failed = |e| Halt::Incomplete(format!("Could not read {rel}. {e}"));
        let meta = match fs::symlink_metadata(&abs) {
            Ok(meta) => meta,
            Err(e) => return Some(failed(e)),
        };
        if !meta.is_dir() && !meta.is_file() {
            return Some(Halt::special(&rel));
        }
        if meta.is_file() {
            let f = Found::file(&rel)
                .sized(meta.len())
                .changed(modified_secs(&meta));
            seen += 1;
            tally.add(&f);
            sink(&f);
            continue;
        }
        if depth >= max_depth {
            return Some(Halt::depth(&rel));
        }
        // A bind mount can make a cycle without a single symbolic link.
        use std::os::unix::fs::MetadataExt;
        if !visited.insert((meta.dev(), meta.ino())) {
            return Some(Halt::Incomplete(format!(
                "{rel} reaches a folder twice. Choose a smaller selection."
            )));
        }
        let entries = match list_dir(&abs) {
            Ok(entries) => entries,
            Err(e) => return Some(failed(e)),
        };
        let f = Found::dir(&rel);
        seen += 1;
        tally.add(&f);
        sink(&f);
        watch.note(tally);
        for e in entries.into_iter().rev() {
            pending.push((format!("{rel}/{}", e.name), depth + 1));
        }
    }
    None
}

/// Where the local pane opens: the user's home.
///
/// Not the process's working directory, which for a `.desktop` launch is `/`
/// and for a `cargo run` is the source tree — neither is anywhere the user
/// keeps files.
#[must_use]
pub fn start_dir() -> PathBuf {
    directories::UserDirs::new()
        .map(|d| d.home_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write as _;

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dir.path().join("uploads")).unwrap();
        fs::create_dir(dir.path().join("assets")).unwrap();
        File::create(dir.path().join("app.js"))
            .unwrap()
            .write_all(&[b'x'; 2048])
            .unwrap();
        File::create(dir.path().join(".env")).unwrap();
        dir
    }

    #[test]
    fn a_local_listing_is_ordered_like_a_remote_one() {
        // The same function orders both panes, so this is really asserting that
        // the local side did not grow its own sort.
        let dir = fixture();
        let names: Vec<String> = list_dir(dir.path())
            .expect("list")
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["assets", "uploads", ".env", "app.js"]);
    }

    #[test]
    fn dotfiles_are_listed_here_too() {
        // Hiding them is a UI toggle, not a lister's decision — the same rule
        // the transport states for the remote side.
        let dir = fixture();
        assert!(list_dir(dir.path())
            .expect("list")
            .iter()
            .any(|e| e.name == ".env"));
    }

    #[test]
    fn sizes_and_modes_come_through() {
        let dir = fixture();
        let entries = list_dir(dir.path()).expect("list");
        let app = entries.iter().find(|e| e.name == "app.js").expect("app.js");
        assert_eq!(app.len, 2048);
        assert!(!app.is_dir);
        // Owner-read is the one bit no umask takes away.
        assert_ne!(app.mode.expect("local files always have a mode") & 0o400, 0);
        assert!(entries.iter().find(|e| e.name == "assets").unwrap().is_dir);
    }

    #[test]
    fn a_broken_symlink_is_still_a_row() {
        // It exists, `ls` shows it, and a pane that silently omits it disagrees
        // with the terminal the user will check against.
        let dir = fixture();
        std::os::unix::fs::symlink(dir.path().join("gone"), dir.path().join("dangling")).unwrap();
        let entries = list_dir(dir.path()).expect("list");
        let link = entries
            .iter()
            .find(|e| e.name == "dangling")
            .expect("broken symlink listed");
        assert!(!link.is_dir, "a link to nothing is not a directory");
    }

    #[test]
    fn a_symlinked_directory_behaves_like_a_directory() {
        // Because double-clicking it should open it.
        let dir = fixture();
        std::os::unix::fs::symlink(dir.path().join("assets"), dir.path().join("shortcut")).unwrap();
        let entries = list_dir(dir.path()).expect("list");
        assert!(
            entries
                .iter()
                .find(|e| e.name == "shortcut")
                .unwrap()
                .is_dir
        );
    }

    #[test]
    fn an_unopenable_directory_is_an_error_not_an_empty_pane() {
        // "Empty" and "you may not look" are different facts, and showing the
        // first for the second is how a user concludes their files are gone.
        let dir = fixture();
        let missing = dir.path().join("not-here");
        assert!(list_dir(&missing).is_err());
    }

    #[test]
    fn realpath_resolves_traversal_the_way_the_remote_side_does() {
        let dir = fixture();
        let noisy = dir.path().join("assets").join("..");
        assert_eq!(
            realpath(&noisy).expect("canonicalize"),
            realpath(dir.path()).expect("canonicalize the root")
        );
    }

    #[test]
    fn realpath_here_needs_the_path_to_exist() {
        // The difference from SFTP's REALPATH, which happily names a file that
        // is not there. Pinned so the asymmetry is deliberate rather than a
        // surprise the first time a pane behaves differently from the other one.
        let dir = fixture();
        assert!(realpath(&dir.path().join("not-here")).is_err());
    }

    // ---- walking ------------------------------------------------------------

    fn walked(dir: &Path, names: &[&str]) -> Vec<Found> {
        let names: Vec<String> = names.iter().map(|s| (*s).to_owned()).collect();
        let mut v = walk(dir, &names, 10_000, 64).expect("walk");
        v.sort_by(|a, b| a.rel.cmp(&b.rel));
        v
    }

    #[test]
    fn transfer_scratch_stays_out_of_interactive_local_walks() {
        let dir = fixture();
        let nested = dir.path().join("assets/.owlery-download-ab1C23");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("file.filepart"), b"partial").unwrap();
        fs::write(dir.path().join("assets/file.filepart"), b"user file").unwrap();
        let found = walked(dir.path(), &["assets"]);
        assert_eq!(found.len(), 2);
        assert_eq!(found[1].rel, "assets/file.filepart");
        assert!(walk(
            &dir.path().join("assets"),
            &[".owlery-download-ab1C23".into()],
            50,
            2
        )
        .is_err());
    }

    #[test]
    fn a_walk_names_everything_relative_to_where_it_started() {
        // Relative, so the planner can replant it anywhere. Absolute paths here
        // would tie the result to the source pane.
        let dir = fixture();
        fs::create_dir(dir.path().join("assets/img")).unwrap();
        File::create(dir.path().join("assets/img/logo.png")).unwrap();
        File::create(dir.path().join("assets/site.css")).unwrap();

        let found = walked(dir.path(), &["assets"]);
        let rels: Vec<&str> = found.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(
            rels,
            [
                "assets",
                "assets/img",
                "assets/img/logo.png",
                "assets/site.css"
            ]
        );
        assert!(found.iter().find(|f| f.rel == "assets/img").unwrap().is_dir);
        assert!(
            !found
                .iter()
                .find(|f| f.rel == "assets/site.css")
                .unwrap()
                .is_dir
        );
    }

    #[test]
    fn an_empty_directory_comes_back_so_it_can_be_recreated() {
        let dir = fixture();
        assert_eq!(walked(dir.path(), &["uploads"]), [Found::dir("uploads")]);
    }

    #[test]
    fn several_selected_names_walk_together() {
        let dir = fixture();
        let found = walked(dir.path(), &["app.js", "uploads", ".env"]);
        let rels: Vec<&str> = found.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(rels, [".env", "app.js", "uploads"]);
    }

    #[test]
    fn a_recursive_operation_never_expands_a_link_outside_the_selection() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("private"), b"unrelated").unwrap();
        fs::create_dir(dir.path().join("project")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("project/link")).unwrap();
        let err = walk(dir.path(), &["project".into()], 100, 64).unwrap_err();
        assert!(err.contains("link"), "{err}");
    }

    #[test]
    fn different_filename_bytes_never_become_the_same_row() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(std::ffi::OsStr::from_bytes(b"bad\xff")),
            b"invalid",
        )
        .unwrap();
        fs::write(dir.path().join("bad\u{fffd}"), b"valid").unwrap();
        let result = list_dir(dir.path());
        assert!(
            result.is_err(),
            "an ambiguous list could change the wrong file: {result:?}"
        );
    }

    #[test]
    fn a_symlink_loop_terminates() {
        // `link -> .` walks forever without the visited set, filling a disk on
        // the way. This is the test that stops that being possible.
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("d")).unwrap();
        File::create(dir.path().join("d/real.txt")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("d"), dir.path().join("d/loop")).unwrap();

        let error = walk(dir.path(), &["d".into()], 100, 64).unwrap_err();
        assert!(error.contains("d/loop"));
    }

    #[test]
    fn a_walk_that_is_too_big_refuses_instead_of_finishing() {
        // Selecting a home directory is one keystroke away, and a walk with no
        // ceiling is a window that never comes back.
        let dir = fixture();
        for i in 0..20 {
            File::create(dir.path().join(format!("f{i}"))).unwrap();
        }
        let names = vec!["app.js".to_owned(), "assets".to_owned()];
        let err = walk(dir.path(), &names, 1, 64).expect_err("should refuse");
        assert!(err.contains("narrow the selection"), "{err}");
    }

    #[test]
    fn the_depth_cap_never_offers_a_truncated_tree_as_a_plan() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = dir.path().to_path_buf();
        for i in 0..6 {
            p = p.join(format!("l{i}"));
            fs::create_dir(&p).unwrap();
        }
        File::create(p.join("deep.txt")).unwrap();

        let names = vec!["l0".to_owned()];
        let shallow = walk(dir.path(), &names, 10_000, 2).unwrap_err();
        assert!(shallow.contains("too deeply"));
        let full = walk(dir.path(), &names, 10_000, 64).expect("walk");
        assert!(full.iter().any(|f| f.rel.ends_with("deep.txt")));
    }

    #[test]
    fn an_unreadable_folder_cannot_be_used_as_an_empty_mirror_source() {
        let dir = fixture();
        let closed = dir.path().join("closed");
        fs::create_dir(&closed).unwrap();
        File::create(closed.join("inside")).unwrap();
        fs::set_permissions(&closed, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        let unreadable = fs::read_dir(&closed).is_err();
        let found = walk(dir.path(), &["closed".into(), "app.js".into()], 10_000, 64);
        fs::set_permissions(&closed, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        if unreadable {
            assert!(found.unwrap_err().contains("closed"));
        } else {
            assert!(found
                .unwrap()
                .iter()
                .any(|file| file.rel == "closed/inside"));
        }
    }

    #[test]
    fn the_pane_opens_somewhere_a_user_keeps_files() {
        let start = start_dir();
        assert!(start.is_absolute(), "{}", start.display());
    }
    #[test]
    fn a_stopped_walk_says_it_stopped_and_keeps_what_it_counted() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let dir = fixture();
        let stop = Arc::new(AtomicBool::new(true));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut watch = Watch::reporting(Arc::clone(&stop), tx);
        let mut seen = 0;
        let halt = walk_into(
            dir.path(),
            &["assets".to_owned()],
            1000,
            64,
            &mut watch,
            &mut |_| seen += 1,
        );
        // Checked before the first entry, so a flag already set walks nothing.
        assert_eq!(halt, Some(Halt::Stopped));
        assert_eq!(seen, 0);
        stop.store(false, Ordering::Relaxed);
        let halt = walk_into(
            dir.path(),
            &["assets".to_owned()],
            1000,
            64,
            &mut watch,
            &mut |_| seen += 1,
        );
        assert_eq!(halt, None);
        assert!(seen > 0);
    }

    #[test]
    fn the_entry_cap_is_a_value_not_a_sentence() {
        // `walk` turns it into words for the copy path; anything measuring
        // needs the fact itself, so the cell can say "at least".
        let dir = fixture();
        let names: Vec<String> = ["assets", "app.js", ".env"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let halt = walk_into(dir.path(), &names, 2, 64, &mut Watch::none(), &mut |_| {});
        assert_eq!(halt, Some(Halt::TooMany(2)));
    }
}
