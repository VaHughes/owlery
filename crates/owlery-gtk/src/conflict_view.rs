// SPDX-License-Identifier: GPL-3.0-or-later

//! Remembering an answer to "already there", one per direction.
//!
//! The dialog in `conflict` asks every time, and asking is the right default:
//! it is the only answer that costs nothing to be wrong about. But somebody
//! mirroring a site downwards every morning answers "replace" forty times a
//! week, and the clients they came from let them stop — WinSCP remembers the
//! overwrite answer, FileZilla has a default action. Both keep **two**
//! answers, because the two questions are not the same question: a download
//! that clashes is usually a stale copy on this machine, an upload that
//! clashes is somebody's live file on the server, and a person who wants
//! downloads to replace quietly very often wants uploads to keep asking.
//!
//! What is decided here, without a display:
//!
//! - which stored answer applies to a transfer, and what it means as a
//!   [`Choice`] — `Ask` means the dialog, everything else means no dialog;
//! - which answers *can* be remembered: the three that apply to a whole batch.
//!   Cancel is not an answer to the question, and a per-file tick list is an
//!   answer to *this* batch and cannot be replayed on the next one;
//! - what the box in the dialog says, so it names the direction it will bind;
//! - what the status line says when a remembered answer was used, because a
//!   transfer that replaced files with no dialog has to say where that rule
//!   came from and how to change it — or it reads as a client that ate a file.

use owlery_settings::ConflictDefault;

use crate::conflict::Choice;

/// The answer a remembered default gives, or `None` for "put up the dialog".
#[must_use]
pub fn standing(default: ConflictDefault) -> Option<Choice> {
    match default {
        ConflictDefault::Ask => None,
        ConflictDefault::Skip => Some(Choice::Skip),
        ConflictDefault::Replace => Some(Choice::Replace),
        ConflictDefault::KeepBoth => Some(Choice::KeepBoth),
    }
}

/// The setting a choice becomes when the user asks for it to be remembered.
///
/// `None` for the two that cannot be: Cancel decided nothing, and a tick list
/// is a decision about these files, not about files in general. The dialog
/// leaves the box off for those rather than letting it be ticked and ignored.
#[must_use]
pub fn remembered_as(choice: &Choice) -> Option<ConflictDefault> {
    match choice {
        Choice::Skip => Some(ConflictDefault::Skip),
        Choice::Replace => Some(ConflictDefault::Replace),
        Choice::KeepBoth => Some(ConflictDefault::KeepBoth),
        Choice::Cancel | Choice::Each(_) => None,
    }
}

/// The label on the remember box. Names the direction, because that is what
/// the answer will be bound to, and "from now on" because it will.
#[must_use]
pub fn remember_label(uploading: bool) -> String {
    format!(
        "Do this for every {} from now on",
        if uploading { "upload" } else { "download" }
    )
}

/// What the status line says when a remembered answer decided a batch.
///
/// Said every time it happens, not once: the rule is invisible otherwise, and
/// the sentence is the only place the user is reminded that they made it and
/// told where to unmake it.
#[must_use]
pub fn applied_line(default: ConflictDefault, clashes: usize, uploading: bool) -> Option<String> {
    let direction = if uploading { "uploads" } else { "downloads" };
    let files = if clashes == 1 {
        "1 file was".to_owned()
    } else {
        format!("{clashes} files were")
    };
    let verb = match default {
        ConflictDefault::Ask => return None,
        ConflictDefault::Skip => "skipped",
        ConflictDefault::Replace => "replaced",
        ConflictDefault::KeepBoth => "kept alongside the old copy",
    };
    Some(format!(
        "{files} already there and {verb} without asking, as set for {direction} — change that in Settings."
    ))
}

/// The footnote under the two choices on the settings screen.
#[must_use]
pub fn settings_note(upload: ConflictDefault, download: ConflictDefault) -> String {
    match (upload, download) {
        (ConflictDefault::Ask, ConflictDefault::Ask) => {
            "Owlery asks before replacing anything, in either direction. The dialog has a \
             box to remember your answer for that direction."
                .to_owned()
        }
        _ => {
            let mut lines = Vec::new();
            if upload != ConflictDefault::Ask {
                lines.push(format!("Uploads: {}.", consequence(upload, "the server")));
            }
            if download != ConflictDefault::Ask {
                lines.push(format!(
                    "Downloads: {}.",
                    consequence(download, "this computer")
                ));
            }
            lines.push(
                "A replaced file is still kept aside for undo, up to the limit below.".to_owned(),
            );
            lines.join(" ")
        }
    }
}

fn consequence(default: ConflictDefault, place: &str) -> String {
    match default {
        ConflictDefault::Ask => "asks first".to_owned(),
        ConflictDefault::Skip => format!("a file already on {place} is left alone, silently"),
        ConflictDefault::Replace => format!("a file already on {place} is replaced, silently"),
        ConflictDefault::KeepBoth => {
            format!("a file already on {place} is kept and the new one gets a numbered name")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn ask_is_the_only_default_that_opens_the_dialog() {
        assert_eq!(standing(ConflictDefault::Ask), None);
        assert_eq!(standing(ConflictDefault::Skip), Some(Choice::Skip));
        assert_eq!(standing(ConflictDefault::Replace), Some(Choice::Replace));
        assert_eq!(standing(ConflictDefault::KeepBoth), Some(Choice::KeepBoth));
    }

    #[test]
    fn only_a_whole_batch_answer_can_be_remembered() {
        assert_eq!(remembered_as(&Choice::Skip), Some(ConflictDefault::Skip));
        assert_eq!(
            remembered_as(&Choice::Replace),
            Some(ConflictDefault::Replace)
        );
        assert_eq!(
            remembered_as(&Choice::KeepBoth),
            Some(ConflictDefault::KeepBoth)
        );
        // Cancel answered nothing; a tick list answered about these files.
        assert_eq!(remembered_as(&Choice::Cancel), None);
        assert_eq!(remembered_as(&Choice::Each(BTreeSet::new())), None);
    }

    #[test]
    fn a_remembered_answer_survives_the_round_trip_through_the_setting() {
        // The safety property: what is stored is exactly what was chosen, so
        // "remember skip" can never come back as "replace".
        for choice in [Choice::Skip, Choice::Replace, Choice::KeepBoth] {
            let stored = remembered_as(&choice).expect("rememberable");
            assert_eq!(standing(stored), Some(choice));
        }
    }

    #[test]
    fn the_box_names_the_direction_it_binds() {
        assert_eq!(remember_label(true), "Do this for every upload from now on");
        assert_eq!(
            remember_label(false),
            "Do this for every download from now on"
        );
    }

    #[test]
    fn using_a_remembered_answer_is_said_and_points_at_settings() {
        let line = applied_line(ConflictDefault::Replace, 3, true).expect("said");
        assert_eq!(
            line,
            "3 files were already there and replaced without asking, as set for uploads — change that in Settings."
        );
        let one = applied_line(ConflictDefault::Skip, 1, false).expect("said");
        assert!(
            one.starts_with("1 file was already there and skipped"),
            "{one}"
        );
        assert!(one.contains("downloads"), "{one}");
        // Nothing to say when the dialog was shown: the user was there.
        assert_eq!(applied_line(ConflictDefault::Ask, 3, true), None);
    }

    #[test]
    fn the_settings_note_states_the_consequence_of_each_choice() {
        let asks = settings_note(ConflictDefault::Ask, ConflictDefault::Ask);
        assert!(asks.contains("asks before replacing"), "{asks}");
        let mixed = settings_note(ConflictDefault::Ask, ConflictDefault::Replace);
        assert!(!mixed.contains("Uploads:"), "{mixed}");
        assert!(
            mixed.contains("Downloads: a file already on this computer is replaced, silently."),
            "{mixed}"
        );
        // The promise that makes a silent replace tolerable is restated
        // beside the choice that needs it.
        assert!(mixed.contains("kept aside for undo"), "{mixed}");
    }
}
