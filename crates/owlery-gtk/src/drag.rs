// SPDX-License-Identifier: GPL-3.0-or-later

//! What a drag carries, and what a drop means.
//!
//! GTK's controllers are in `browser` and `tabs`. Both require an in-process
//! GdkDrag before accepting internal text. A marker describes the format only.
//! The folder identifier keeps a drag tied to the original folder without
//! putting the full path on the clipboard. See the drag and tabdrop uitests.

use std::collections::BTreeMap;
use std::path::Path;

/// Prefix identifying a payload as one of ours.
pub const MARKER: &str = "owlery-selection:";

/// The prefix on a *bookmark* being dragged inside the sidebar.
///
/// A second marker rather than a second field on the first one: these two
/// payloads mean entirely different things — one is "copy these files across",
/// the other is "re-file this row" — and a drop target that accepted both would
/// be one `if` away from transferring a bookmark or filing a file. `decode`
/// refuses this prefix for the same reason it refuses text that is not ours.
pub const BOOKMARK_MARKER: &str = "owlery-bookmark:";

/// The prefix on a *tab* being dragged along the strip.
///
/// A third marker, for the reason there is a second: the three payloads mean
/// three unrelated things, and a target that accepted more than one of them
/// would be one `if` away from transferring files when the user meant to
/// rearrange their tabs. A tab's button is the one widget in the window that
/// is a drop target for two of them at once — files land *in* the session,
/// tabs land *beside* it — so keeping them unmistakable is not theoretical
/// here.
pub const TAB_MARKER: &str = "owlery-tab:";

/// The payload for dragging the tab with this id.
///
/// The **id**, not the position. A drag is the one gesture during which the
/// strip can be rearranged under the payload — dropping tab 3 to the left of
/// tab 1 renumbers both — and an index captured when the drag began would name
/// whatever had moved into that slot by the time it ended.
#[must_use]
pub fn encode_tab(id: u64) -> String {
    format!("{TAB_MARKER}{id}")
}

/// The tab a strip drop is carrying, or `None` for anything else.
#[must_use]
pub fn decode_tab(payload: &str) -> Option<u64> {
    payload.strip_prefix(TAB_MARKER)?.parse().ok()
}

/// The payload for dragging the bookmark at `index`.
#[must_use]
pub fn encode_bookmark(index: usize) -> String {
    format!("{BOOKMARK_MARKER}{index}")
}

/// The bookmark a sidebar drop is carrying, or `None` for anything else.
///
/// Deliberately strict: a stray text drop from another application must not be
/// read as an index into the user's saved list.
#[must_use]
pub fn decode_bookmark(payload: &str) -> Option<usize> {
    payload.strip_prefix(BOOKMARK_MARKER)?.parse().ok()
}

/// What an internal drag carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dragged {
    /// Which pane it left, as the word the encoder wrote.
    pub side: String,
    /// Which tab it left. Needed once a drop can land on *another* tab: the
    /// names are relative to the source pane's directory, and only the tab
    /// that owns that pane knows what the directory is.
    pub tab: u64,
    /// Changes on navigation or reconnection, but not on refresh.
    pub folder: u64,
    pub names: Vec<String>,
}

/// Build the payload for a drag out of `side` in `tab` carrying `names`.
///
/// The first line is `side tab folder`, space-separated: no field can contain a
/// space, and a file name — which can — never appears on that line.
///
/// One name per line, with `%`, newline and carriage return written as `%25`,
/// `%0A` and `%0D`. A file name may contain a newline, and the listing comes
/// from the server, so one row named `photo.jpg\nsecret.db` used to arrive as
/// two names and fetch a file nobody chose. A carriage return needs it too:
/// `str::lines` drops one at the end of a line, which renamed the file.
#[must_use]
pub fn encode(side: &str, tab: u64, folder: u64, names: &[String]) -> String {
    let names: Vec<String> = names.iter().map(|n| escape(n)).collect();
    format!("{MARKER}{side} {tab} {folder}\n{}", names.join("\n"))
}

fn escape(name: &str) -> String {
    name.replace('%', "%25")
        .replace('\n', "%0A")
        .replace('\r', "%0D")
}

/// The reverse of [`escape`]. `None` for a `%` that is not one of the three,
/// which no payload of ours contains.
fn unescape(line: &str) -> Option<String> {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        let code = rest.get(at + 1..at + 3)?;
        out.push(match code {
            "25" => '%',
            "0A" => '\n',
            "0D" => '\r',
            _ => return None,
        });
        rest = &rest[at + 3..];
    }
    out.push_str(rest);
    Some(out)
}

/// Read a payload back, or `None` if it is not ours.
///
/// Rejects rather than guesses. A drop of arbitrary text is a normal thing for a
/// window to receive and the wrong thing to interpret as a file transfer.
#[must_use]
pub fn decode(payload: &str) -> Option<Dragged> {
    let rest = payload.strip_prefix(MARKER)?;
    // Split on newline only: `lines` would also eat a `\r`, and a raw one
    // cannot be in a payload we wrote.
    let mut lines = rest.split('\n');
    let mut head = lines.next()?.split(' ');
    let side = head.next()?.to_owned();
    if !matches!(side.as_str(), "local" | "remote") {
        return None;
    }
    let tab: u64 = head.next()?.parse().ok()?;
    let folder = head.next()?.parse().ok()?;
    let names: Vec<String> = lines
        .filter(|l| !l.is_empty())
        .map(unescape)
        .collect::<Option<_>>()?;
    if head.next().is_some()
        || names.is_empty()
        || !names.iter().all(|n| owlery_transport::is_entry_name(n))
    {
        return None;
    }
    Some(Dragged {
        side,
        tab,
        folder,
        names,
    })
}

/// What a drop on a tab's button means.
///
/// The tab strip is the one drop target that can receive a drag from a
/// *different* session, so it has cases a pane never sees. WinSCP's request
/// (#851) is the first arm: files from this machine, sent to that session's
/// remote folder. The others are said rather than silently ignored, because a
/// drop that does nothing is indistinguishable from a drop that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabDrop {
    /// Local files, from the pane in `from_tab`: upload them to the target
    /// tab's remote folder.
    SendLocal { from_tab: u64, names: Vec<String> },
    /// Dropped back on the tab it came from: nothing to do.
    SameTab,
    /// Copying between two servers needs a separate reviewed plan.
    RemoteToRemote,
}

impl TabDrop {
    /// The status line for the arms that do nothing.
    #[must_use]
    pub const fn refusal(&self) -> Option<&'static str> {
        match self {
            TabDrop::SendLocal { .. } => None,
            TabDrop::SameTab => Some("That is the tab it came from."),
            TabDrop::RemoteToRemote => {
                Some("Use “Copy to another saved server” to review a transfer between servers.")
            }
        }
    }
}

/// Decide what dropping `dragged` on the button of `target_tab` means.
#[must_use]
pub fn onto_tab(dragged: &Dragged, target_tab: u64) -> TabDrop {
    if dragged.tab == target_tab {
        return TabDrop::SameTab;
    }
    if dragged.side == "local" {
        TabDrop::SendLocal {
            from_tab: dragged.tab,
            names: dragged.names.clone(),
        }
    } else {
        TabDrop::RemoteToRemote
    }
}

/// What to write on the thing that follows the pointer.
///
/// Without an explicit drag icon GTK renders the payload itself, which put the
/// literal text `owlery-selection:local` on screen during a drag — an internal
/// marker shown to the user as if it meant something.
#[must_use]
pub fn summary(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        many => format!("{} items", many.len()),
    }
}

/// Group dropped absolute paths by the directory each came from.
///
/// A multi-select in a file manager can span directories, and the transfer
/// planner names things relative to one source directory — so a drop becomes one
/// copy per directory rather than one copy with paths the planner cannot place.
///
/// Refuse the whole selection if even one name cannot be represented.
/// Sending just some of the user's files would look like success.
#[must_use]
pub fn group_by_parent(paths: &[&Path]) -> Vec<(String, Vec<String>)> {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for path in paths {
        let (Some(name), Some(parent)) = (
            path.file_name().and_then(|n| n.to_str()),
            path.parent().and_then(Path::to_str).map(str::to_owned),
        ) else {
            return Vec::new();
        };
        if !path.is_absolute()
            || !owlery_transport::is_entry_name(name)
            || owlery_daemon::engine::is_transfer_staging(name)
        {
            return Vec::new();
        }
        grouped.entry(parent).or_default().push(name.to_owned());
    }
    grouped.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_payload_survives_the_round_trip() {
        let payload = encode("local", 7, 42, &names(&["a.txt", "notes", "b c.md"]));
        let got = decode(&payload).expect("ours");
        assert_eq!(got.side, "local");
        assert_eq!(got.tab, 7);
        assert_eq!(got.folder, 42);
        assert_eq!(got.names, names(&["a.txt", "notes", "b c.md"]));
    }

    #[test]
    fn a_payload_without_a_tab_is_not_ours_any_more() {
        // The tab is what makes a drop on another tab safe to act on; a
        // payload missing it is from something that is not this build.
        assert_eq!(decode(&format!("{MARKER}local\na.txt")), None);
        assert_eq!(decode(&format!("{MARKER}local x\na.txt")), None);
        assert_eq!(decode(&format!("{MARKER}local 1\na.txt")), None);
    }

    #[test]
    fn a_drop_on_a_tab_sends_local_files_and_refuses_the_rest() {
        let local = Dragged {
            side: "local".into(),
            tab: 1,
            folder: 42,
            names: names(&["a.txt"]),
        };
        assert_eq!(
            onto_tab(&local, 2),
            TabDrop::SendLocal {
                from_tab: 1,
                names: names(&["a.txt"])
            }
        );
        assert_eq!(onto_tab(&local, 1), TabDrop::SameTab);
        let remote = Dragged {
            side: "remote".into(),
            ..local.clone()
        };
        assert_eq!(onto_tab(&remote, 2), TabDrop::RemoteToRemote);
        // Every arm that does nothing says why; the one that does says nothing.
        assert!(onto_tab(&remote, 2).refusal().is_some());
        assert!(onto_tab(&local, 1).refusal().is_some());
        assert!(onto_tab(&local, 2).refusal().is_none());
    }

    #[test]
    fn a_bookmark_payload_and_a_file_payload_cannot_be_confused() {
        // They mean opposite things — "re-file this row" and "copy these files
        // across" — so a target that accepted both is one `if` away from
        // transferring a bookmark.
        let bookmark = encode_bookmark(3);
        assert_eq!(decode_bookmark(&bookmark), Some(3));
        assert!(decode(&bookmark).is_none(), "not a file selection");

        let files = encode("local", 1, 42, &["a.txt".to_owned()]);
        assert!(decode_bookmark(&files).is_none(), "not a bookmark");
    }

    #[test]
    fn the_three_payloads_are_mutually_unreadable() {
        // A tab's button accepts files *and* tabs, so these two travelling as
        // the same GType is not a hypothetical: one sends bytes to a server,
        // the other rearranges a strip.
        let tab = encode_tab(4);
        assert_eq!(decode_tab(&tab), Some(4));
        assert!(decode(&tab).is_none(), "not a file selection");
        assert!(decode_bookmark(&tab).is_none(), "not a bookmark");

        let files = encode("local", 1, 42, &["a.txt".to_owned()]);
        assert_eq!(decode_tab(&files), None);
        assert_eq!(decode_tab(&encode_bookmark(1)), None);
    }

    #[test]
    fn a_stray_text_drop_is_not_a_tab_either() {
        // The ids are a window's own counter, so a number dropped from anywhere
        // else names a real tab by coincidence. Refused rather than acted on.
        assert_eq!(decode_tab("4"), None);
        assert_eq!(decode_tab(""), None);
        assert_eq!(decode_tab("owlery-tab:"), None);
        assert_eq!(decode_tab("owlery-tab:-1"), None);
        assert_eq!(decode_tab("owlery-tab:nope"), None);
    }

    #[test]
    fn a_stray_text_drop_is_not_an_index_into_the_saved_list() {
        // Anything can be dropped on a window. Reading "3" from a text editor
        // as "move bookmark 3" would let another application rearrange the
        // user's saved connections.
        assert_eq!(decode_bookmark("3"), None);
        assert_eq!(decode_bookmark(""), None);
        assert_eq!(decode_bookmark("owlery-bookmark:"), None);
        assert_eq!(decode_bookmark("owlery-bookmark:-1"), None);
        assert_eq!(decode_bookmark("owlery-bookmark:nope"), None);
    }

    #[test]
    fn text_that_is_not_ours_is_refused_rather_than_guessed_at() {
        // A window receiving a dropped line of text is normal; treating it as a
        // file transfer is not.
        assert_eq!(decode("https://example.com/"), None);
        assert_eq!(decode(""), None);
        assert_eq!(decode("local\na.txt"), None, "no marker");
        // Ours, but saying nothing.
        assert_eq!(decode(MARKER), None);
        assert_eq!(decode(&format!("{MARKER}local 1")), None, "no names");
        assert_eq!(decode(&format!("{MARKER} 1\na.txt")), None, "no side");
        for bad in [
            "local 1 42\n../file",
            "local 1 42\n.",
            "remote 1 42\n/",
            "local 1 42\n..",
            "local 1 42\na\nb/c",
            "unknown 1 42\nfile",
            "local 1 42 extra\nfile",
        ] {
            assert!(decode(&format!("{MARKER}{bad}")).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn blank_lines_do_not_become_files_called_nothing() {
        // A trailing newline in a payload would otherwise produce an empty name,
        // and a transfer of "" is a request the server has to refuse.
        let got = decode(&format!("{MARKER}remote 1 42\na.txt\n\nb.txt\n")).expect("ours");
        assert_eq!(got.names, names(&["a.txt", "b.txt"]));
    }

    #[test]
    fn a_name_with_a_newline_in_it_is_still_one_name() {
        // It used to arrive as two. The listing is the server's to write, so a
        // row named `photo.jpg\nsecret.db` fetched a file nobody selected.
        let odd = names(&["photo.jpg\nsecret.db", "cr\r", "100%", "%0A", "plain"]);
        let got = decode(&encode("remote", 1, 42, &odd)).expect("ours");
        assert_eq!(got.names, odd);
    }

    #[test]
    fn a_payload_with_an_escape_we_never_write_is_not_ours() {
        assert_eq!(decode(&format!("{MARKER}remote 1 42\na%41b")), None);
        assert_eq!(decode(&format!("{MARKER}remote 1 42\nends%")), None);
    }

    #[test]
    fn a_drag_says_what_it_is_carrying() {
        assert_eq!(summary(&names(&["a.txt"])), "a.txt");
        assert_eq!(summary(&names(&["a.txt", "b.txt"])), "2 items");
        assert_eq!(summary(&[]), "");
    }

    #[test]
    fn a_drop_is_grouped_by_the_directory_each_file_came_from() {
        // A file-manager multi-select can span directories, and the planner
        // names things relative to one source directory.
        let paths: Vec<PathBuf> = ["/a/one.txt", "/b/two.txt", "/a/three.txt"]
            .iter()
            .map(PathBuf::from)
            .collect();
        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        assert_eq!(
            group_by_parent(&refs),
            vec![
                ("/a".to_owned(), names(&["one.txt", "three.txt"])),
                ("/b".to_owned(), names(&["two.txt"])),
            ]
        );
    }

    #[test]
    fn a_mixed_drop_cannot_silently_send_only_the_valid_files() {
        use std::os::unix::ffi::OsStrExt;
        let bad = Path::new(std::ffi::OsStr::from_bytes(b"/work/\xff"));
        assert!(group_by_parent(&[Path::new("/work/report"), bad]).is_empty());
    }

    #[test]
    fn a_path_with_nothing_to_transfer_is_refused() {
        let root = PathBuf::from("/");
        let refs: Vec<&Path> = vec![root.as_path()];
        assert!(group_by_parent(&refs).is_empty());
    }
}
