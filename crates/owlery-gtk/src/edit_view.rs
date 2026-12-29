// SPDX-License-Identifier: GPL-3.0-or-later

//! What the window decides about editing a file in place.
//!
//! The display-free half of the feature, the way `browse_view` and `queue_view`
//! are for theirs (invariant 3): whether the action applies, what launches the
//! editor, and every sentence the user reads about a session. `browser` renders
//! the answers.
//!
//! The work itself is the daemon's — `owlery_daemon::edit` has the loop, and
//! the argument for why it is there and not here. What is genuinely the
//! window's is the one thing a process without a display could not do, which is
//! put the file in front of a person.

use std::path::Path;

/// Why Ctrl+E does nothing, when it does nothing.
///
/// Each of these is a sentence rather than a silent no-op, because a shortcut
/// that sometimes does nothing and never says why is a shortcut people stop
/// trusting — and this one is bound by default, so it will be pressed by
/// accident.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The local pane. Not an oversight and not a limitation worth lifting
    /// here: the whole feature is "fetch it, watch it, send it back", and a
    /// file already on this machine has none of those three steps. Opening it
    /// would make one key mean two different things depending on which pane had
    /// the keyboard, which is exactly how a binding stops being predictable.
    LocalPane,
    /// Nothing picked.
    NothingSelected,
    /// A folder, or a folder among the selection.
    NotAFile(String),
    /// More than one file. Deliberately refused rather than opening several
    /// editors: the status line, the "what is unsent" question and the stop
    /// action are all per file, and a key that quietly starts six sessions is
    /// six things to close.
    TooMany(usize),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::LocalPane => f.write_str(
                "Editing in place is for files on the server — this pane is already on \
                 this machine",
            ),
            Refusal::NothingSelected => f.write_str("Pick a file to edit"),
            Refusal::NotAFile(name) => write!(f, "{name} is a folder, not a file"),
            Refusal::TooMany(n) => {
                write!(f, "Pick one file to edit — {n} are selected")
            }
        }
    }
}

/// One row of a selection, as much of it as this module needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picked {
    pub name: String,
    pub is_dir: bool,
}

/// Which file Ctrl+E is about, or why it is about none.
///
/// `remote` is `false` for the local pane, which is the only thing about the
/// pane this needs to know — the rest of the decision is about the selection.
///
/// # Errors
/// The sentence to put in the status line.
pub fn chosen(remote: bool, selection: &[Picked]) -> Result<&str, Refusal> {
    if !remote {
        return Err(Refusal::LocalPane);
    }
    match selection {
        [] => Err(Refusal::NothingSelected),
        [one] if one.is_dir => Err(Refusal::NotAFile(one.name.clone())),
        [one] => Ok(&one.name),
        // A folder in a multiple selection is reported as a folder, not as
        // "too many": it is the more specific fact, and the one the user can
        // act on without counting.
        many => match many.iter().find(|p| p.is_dir) {
            Some(dir) => Err(Refusal::NotAFile(dir.name.clone())),
            None => Err(Refusal::TooMany(many.len())),
        },
    }
}

/// How to open the working copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// Hand it to the desktop, which already knows what opens a `.conf`.
    Desktop,
    /// Run this, exactly. First element is the program.
    Command(Vec<String>),
}

/// Turn the editor setting and a path into something runnable.
///
/// A `%f` anywhere in the setting is replaced by the path; without one the path
/// is appended. Both conventions are in the wild — `.desktop` files use `%f`,
/// and every `$EDITOR`-shaped setting appends — and supporting only the second
/// would put the path after `--wait` in `code --wait %f`, which happens to work
/// and would not for a command whose flags come last.
///
/// Splitting is on whitespace and nothing cleverer. A shell would be the
/// alternative and is the wrong one: it would make a path with a space in it
/// depend on quoting the user did not do, and this path is ours to choose, so
/// the argument never needs quoting. Someone who really wants a pipeline can
/// name a script.
#[must_use]
pub fn launch(setting: &str, path: &Path) -> Launch {
    let setting = setting.trim();
    if setting.is_empty() {
        return Launch::Desktop;
    }
    let file = path.to_string_lossy().into_owned();
    let mut argv: Vec<String> = setting
        .split_whitespace()
        .map(|word| word.replace("%f", &file))
        .collect();
    if !setting.contains("%f") {
        argv.push(file);
    }
    if argv.is_empty() {
        return Launch::Desktop;
    }
    Launch::Command(argv)
}

/// One session, as much of it as the window shows. Mirrors the daemon's
/// `EditView` rather than re-deriving anything from it: the states are the
/// daemon's to decide, and a window that recomputed one would eventually
/// disagree with the process doing the work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    pub id: u64,
    pub host: String,
    pub remote: String,
    pub state: String,
    pub note: String,
    pub saves: u32,
    pub unsent: bool,
    pub kept: Vec<String>,
}

impl Open {
    /// The file's own name, which is what a status line has room for.
    #[must_use]
    pub fn name(&self) -> &str {
        let trimmed = self.remote.trim_end_matches('/');
        match trimmed.rsplit('/').next() {
            Some(n) if !n.is_empty() => n,
            _ => trimmed,
        }
    }
}

/// The session a window should be talking about, of the ones it can see.
///
/// "Most interesting" is the one with something to say — a refusal outranks a
/// save in flight, which outranks a file sitting quietly open — because a
/// status line holds one sentence and the one worth having is the one the user
/// has to act on. Ties go to the oldest, so a bar does not swap between two
/// equally quiet sessions on every tick.
#[must_use]
pub fn most_interesting(open: &[Open]) -> Option<&Open> {
    open.iter().min_by_key(|s| {
        let rank = match s.state.as_str() {
            "stale" | "failed" => 0,
            "ready" if !s.note.is_empty() => 1,
            "saving" => 2,
            "fetching" => 3,
            _ => 4,
        };
        (rank, s.id)
    })
}

/// The bar shown while this window's host has files open in an editor.
///
/// `None` when there is nothing to show, which is the ordinary case: a bar that
/// was always there would be permanent chrome for a feature used occasionally.
///
/// It exists because without it the feature has no *off*. `Begin` had a caller
/// and `End` did not, so a session started by accident kept a working copy and
/// a poll for the life of the daemon, and the only sign of it was a status line
/// that the next thing to happen would overwrite. A status line is the wrong
/// home for a state that outlives the sentence.
#[must_use]
pub fn banner(open: &[Open], host: &str) -> Option<Banner> {
    let mine: Vec<Open> = open.iter().filter(|o| o.host == host).cloned().collect();
    let subject = most_interesting(&mine)?;
    let others = mine.len() - 1;
    Some(Banner {
        id: subject.id,
        headline: status(subject),
        detail: format!(
            "{}{}",
            match others {
                0 => subject.remote.clone(),
                1 => format!("{} — and one other file is open", subject.remote),
                n => format!("{} — and {n} other files are open", subject.remote),
            },
            if subject.kept.is_empty() {
                String::new()
            } else {
                format!(" — earlier edits kept at {}", subject.kept.join(", "))
            }
        ),
        reload: matches!(subject.state.as_str(), "stale" | "failed"),
        // Said on the button rather than in a dialog afterwards. Stopping is
        // not destructive — the daemon keeps a working copy it cannot show the
        // server has — so a confirmation would be a question with one sensible
        // answer; what the user actually needs is to know *before* pressing it
        // that there is something the server has not got.
        stop: if subject.unsent {
            "Stop editing — keeps what was not sent".to_owned()
        } else {
            "Stop editing".to_owned()
        },
    })
}

/// What the edit bar says, and which session its button acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Banner {
    pub id: u64,
    pub headline: String,
    pub detail: String,
    pub stop: String,
    pub reload: bool,
}

/// What the status line says about one session.
///
/// The daemon's `note` is preferred wherever it has one, and that is the whole
/// rule: it is the only participant that knows *why* — which of the three ways
/// a save can be refused happened, or which of the many ways a connection can
/// fail did. A sentence invented here would be a second answer to a question
/// already answered, and the one that went stale would be this one.
#[must_use]
pub fn status(open: &Open) -> String {
    let name = open.name();
    match open.state.as_str() {
        "fetching" => format!("Fetching {name} to edit…"),
        "saving" => format!("Saving {name}…"),
        // The save count is the reassurance the feature needs most: the whole
        // promise is that saving in an editor reaches the server, and a status
        // line that said only "Editing app.conf" would be true before the first
        // save had gone anywhere.
        "ready" if !open.note.is_empty() => format!("Editing {name} — {}", open.note),
        "ready" if open.saves == 0 => format!("Editing {name} — saving sends it back"),
        "ready" if open.saves == 1 => format!("Editing {name} — sent back once"),
        "ready" => format!("Editing {name} — sent back {} times", open.saves),
        "stale" | "failed" if !open.note.is_empty() => open.note.clone(),
        "stale" => format!("{name} changed on the server; nothing was sent"),
        _ => format!("Could not send {name} back"),
    }
}

/// What to say when a session ends.
///
/// `kept` is the path the daemon left the working copy at, empty when it
/// removed it. The path is *named* rather than described, because it is the
/// only way back to work that has not reached the server, and "your changes
/// were kept" without a location is a sentence that has to be true and useless
/// at the same time.
#[must_use]
pub fn ended(name: &str, kept: &str) -> String {
    if kept.is_empty() {
        format!("Stopped editing {name}. The server has every change.")
    } else {
        format!("Stopped editing {name}. What was not sent is still at {kept}")
    }
}

/// Whether closing a tab or a session costs the user anything.
///
/// Used to decide whether to ask. Only `unsent` counts: a session that is
/// merely `saving` will finish on its own, because the daemon owns it and does
/// not stop when the window does — which is the entire reason the loop lives
/// there.
#[must_use]
pub fn would_lose_work(open: &[Open]) -> Vec<&Open> {
    open.iter().filter(|o| o.unsent).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> Picked {
        Picked {
            name: name.to_owned(),
            is_dir: false,
        }
    }
    fn dir(name: &str) -> Picked {
        Picked {
            name: name.to_owned(),
            is_dir: true,
        }
    }

    #[test]
    fn idle_check_errors_remain_visible_in_a_ready_session() {
        let mut session = open("ready", 0);
        session.note = "Could not check the server copy: offline".into();
        assert!(status(&session).contains("offline"));
        session.id = 2;
        let mut clean = open("ready", 0);
        clean.id = 1;
        assert_eq!(most_interesting(&[clean, session]).unwrap().id, 2);
    }

    #[test]
    fn one_remote_file_is_the_only_thing_this_is_about() {
        assert_eq!(chosen(true, &[file("app.conf")]), Ok("app.conf"));
        assert_eq!(chosen(true, &[]), Err(Refusal::NothingSelected));
        assert_eq!(
            chosen(true, &[dir("assets")]),
            Err(Refusal::NotAFile("assets".to_owned()))
        );
        assert_eq!(
            chosen(true, &[file("a"), file("b"), file("c")]),
            Err(Refusal::TooMany(3))
        );
        // The more specific fact wins: a user can act on "assets is a folder"
        // without counting what they selected.
        assert_eq!(
            chosen(true, &[file("a"), dir("assets")]),
            Err(Refusal::NotAFile("assets".to_owned()))
        );
    }

    #[test]
    fn the_local_pane_is_refused_with_a_reason_rather_than_silently() {
        // Bound by default, so it will be pressed by accident, and a shortcut
        // that sometimes does nothing and never says why is one people stop
        // trusting.
        assert_eq!(chosen(false, &[file("app.conf")]), Err(Refusal::LocalPane));
        assert!(!Refusal::LocalPane.to_string().is_empty());
        for refusal in [
            Refusal::LocalPane,
            Refusal::NothingSelected,
            Refusal::NotAFile("x".to_owned()),
            Refusal::TooMany(2),
        ] {
            assert!(
                !refusal.to_string().is_empty(),
                "every refusal is a sentence: {refusal:?}"
            );
        }
    }

    #[test]
    fn no_editor_setting_means_whatever_the_desktop_already_opens_it_with() {
        // And deliberately not `$EDITOR`, which on most machines names a
        // terminal program that a GTK app launching it has nowhere to put.
        assert_eq!(launch("", Path::new("/tmp/a.conf")), Launch::Desktop);
        assert_eq!(launch("   ", Path::new("/tmp/a.conf")), Launch::Desktop);
    }

    #[test]
    fn an_editor_command_takes_its_arguments_where_it_says() {
        assert_eq!(
            launch("gnome-text-editor", Path::new("/tmp/a.conf")),
            Launch::Command(vec![
                "gnome-text-editor".to_owned(),
                "/tmp/a.conf".to_owned()
            ])
        );
        // Appending would put the file after `--wait`, which happens to work
        // here and would not for a command whose flags come last.
        assert_eq!(
            launch("code --wait %f", Path::new("/tmp/a.conf")),
            Launch::Command(vec![
                "code".to_owned(),
                "--wait".to_owned(),
                "/tmp/a.conf".to_owned()
            ])
        );
        assert_eq!(
            launch("code --wait", Path::new("/tmp/a.conf")),
            Launch::Command(vec![
                "code".to_owned(),
                "--wait".to_owned(),
                "/tmp/a.conf".to_owned()
            ])
        );
    }

    #[test]
    fn a_path_with_a_space_is_one_argument() {
        // Because it is split on the *setting*, never on the path — the path is
        // ours to choose, so it never needs quoting the user did not do.
        let Launch::Command(argv) = launch("vi", Path::new("/tmp/my notes.txt")) else {
            panic!("a named editor is a command");
        };
        assert_eq!(argv, vec!["vi".to_owned(), "/tmp/my notes.txt".to_owned()]);
    }

    fn open(state: &str, saves: u32) -> Open {
        Open {
            id: 1,
            host: "prod".to_owned(),
            remote: "/srv/www/app.conf".to_owned(),
            state: state.to_owned(),
            note: String::new(),
            saves,
            unsent: false,
            kept: Vec::new(),
        }
    }

    #[test]
    fn the_status_line_says_whether_anything_has_actually_gone_back() {
        // The whole promise of the feature is that saving reaches the server,
        // so "Editing app.conf" alone would be true before it ever had.
        assert_eq!(status(&open("fetching", 0)), "Fetching app.conf to edit…");
        assert_eq!(
            status(&open("ready", 0)),
            "Editing app.conf — saving sends it back"
        );
        assert_eq!(
            status(&open("ready", 1)),
            "Editing app.conf — sent back once"
        );
        assert_eq!(
            status(&open("ready", 4)),
            "Editing app.conf — sent back 4 times"
        );
        assert_eq!(status(&open("saving", 1)), "Saving app.conf…");
    }

    #[test]
    fn the_daemon_s_own_reason_is_what_is_shown() {
        // It is the only participant that knows which of the three ways a save
        // can be refused happened. A sentence invented here would be a second
        // answer to a question already answered.
        let mut stale = open("stale", 2);
        stale.note = "app.conf is 90000000 bytes, over the limit".to_owned();
        assert_eq!(status(&stale), stale.note);

        // And there is still a sentence when there is no note, because a status
        // line that goes blank on a failure is the worst of the options.
        assert_eq!(
            status(&open("stale", 2)),
            "app.conf changed on the server; nothing was sent"
        );
        assert_eq!(status(&open("failed", 0)), "Could not send app.conf back");
    }

    #[test]
    fn ending_a_session_names_the_file_it_kept() {
        // "Your changes were kept" without a location is a sentence that has to
        // be true and useless at the same time.
        assert_eq!(
            ended("app.conf", "/home/u/.local/state/owlery/edit/3/app.conf"),
            "Stopped editing app.conf. What was not sent is still at \
             /home/u/.local/state/owlery/edit/3/app.conf"
        );
        assert_eq!(
            ended("app.conf", ""),
            "Stopped editing app.conf. The server has every change."
        );
    }

    #[test]
    fn only_unsent_work_is_worth_asking_about() {
        // A session that is merely saving finishes on its own: the daemon owns
        // it and does not stop when the window does, which is the entire reason
        // the loop lives there.
        let mut saving = open("saving", 0);
        saving.unsent = false;
        let mut unsent = open("stale", 0);
        unsent.unsent = true;
        unsent.id = 2;
        let all = [saving, unsent];
        let at_risk = would_lose_work(&all);
        assert_eq!(at_risk.len(), 1);
        assert_eq!(at_risk[0].id, 2);
    }

    #[test]
    fn the_bar_talks_about_the_session_that_needs_something() {
        // A status line holds one sentence, so it has to be the one the user has
        // to act on — not whichever session was listed first.
        let mut quiet = open("ready", 3);
        quiet.id = 1;
        let mut refused = open("stale", 1);
        refused.id = 2;
        refused.remote = "/srv/www/nginx.conf".to_owned();
        refused.note = "nginx.conf changed on the server".to_owned();
        refused.unsent = true;
        let bar = banner(&[quiet, refused], "prod").expect("a bar");
        assert_eq!(bar.id, 2);
        assert_eq!(bar.headline, "nginx.conf changed on the server");
        assert!(bar.detail.contains("one other file is open"));
        // And the button says what pressing it costs, before it is pressed.
        assert_eq!(bar.stop, "Stop editing — keeps what was not sent");
    }

    #[test]
    fn recovery_is_offered_only_after_failure_and_names_every_kept_copy() {
        for state in ["ready", "fetching", "saving"] {
            assert!(!banner(&[open(state, 0)], "prod").unwrap().reload);
        }
        for state in ["stale", "failed"] {
            let mut session = open(state, 1);
            session.kept = vec![
                "/state/edit/1/app.conf".into(),
                "/state/edit/2/app.conf".into(),
            ];
            let bar = banner(&[session], "prod").unwrap();
            assert!(bar.reload);
            assert!(bar.detail.contains("/state/edit/1/app.conf"));
            assert!(bar.detail.contains("/state/edit/2/app.conf"));
        }
    }

    #[test]
    fn the_bar_is_only_about_this_window_s_host() {
        // The daemon's list is every session on the machine; a tab on staging
        // must not offer to stop one on prod.
        let mut elsewhere = open("ready", 0);
        elsewhere.host = "staging".to_owned();
        assert_eq!(banner(&[elsewhere], "prod"), None);
        assert_eq!(banner(&[], "prod"), None, "no bar when nothing is open");
        let here = open("ready", 0);
        let bar = banner(std::slice::from_ref(&here), "prod").expect("a bar");
        assert_eq!(bar.detail, "/srv/www/app.conf", "one file names itself");
        assert_eq!(
            bar.stop, "Stop editing",
            "nothing at stake, nothing to warn about"
        );
    }

    #[test]
    fn a_sessions_name_is_the_leaf_of_its_path() {
        assert_eq!(open("ready", 0).name(), "app.conf");
        let mut odd = open("ready", 0);
        odd.remote = "app.conf".to_owned();
        assert_eq!(odd.name(), "app.conf");
    }
}
