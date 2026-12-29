// SPDX-License-Identifier: GPL-3.0-or-later

//! `owlery` — the window.
//!
//! Handles local command-line options before opening GTK, then forwards
//! connection and file requests to the application on the session bus.
//!
//! Usage:
//!
//! ```text
//! owlery                                 # the connect sheet
//! owlery <host-alias>                    # skip it: a Host from ~/.ssh/config
//! owlery <host-alias> <remote-path>      # ...opening somewhere other than home
//! owlery --send <file>...                # files to upload: a drop on the icon
//! OWLERY_SSH_CONFIG=path owlery [alias]  # ...from a config of your choosing
//! ```
//!
//! One instance. A second `owlery` while the window is open hands its
//! arguments to the running one (`cli.rs` reads them, `inbox.rs` holds the
//! files), so dropping on the icon works whether or not the window is up.
//!
//! The alias is passed to `ssh` verbatim. Owlery never parses ssh_config itself
//! (by design), so `ProxyJump`, `HostName`, `Port` and `IdentityFile`
//! all work here because they work in `ssh`.
//!
//! Naming a host skips the sheet on purpose: someone who typed it has already
//! chosen, and asking again in a dialog would be the app not listening.

use std::path::PathBuf;
use std::process::ExitCode;

use gtk4::prelude::*;
use gtk4::{gdk, Application};
use owlery_gtk::window;

const APP_ID: &str = "io.owlery.Owlery";

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "owlery=info,warn".into()),
        )
        .init();

    // Parsed before GTK sees anything. `Application` would otherwise try to
    // interpret our arguments as its own and fail on an unknown option — and
    // help and usage errors belong to the process the user typed into, not to
    // a window that may already be open somewhere else.
    // `args()` panics on an argument that is not UTF-8, which a file name on
    // Linux may be. GApplication forwards arguments as strings, so such a name
    // cannot be passed on yet; it is refused in a sentence instead of a crash.
    let args: Vec<String> = match std::env::args_os()
        .map(std::ffi::OsString::into_string)
        .collect::<Result<_, _>>()
    {
        Ok(args) => args,
        Err(bad) => {
            eprintln!(
                "owlery: {} is not valid UTF-8. Rename the file or folder using a UTF-8 name and try again.",
                std::path::Path::new(&bad).display()
            );
            return ExitCode::from(2);
        }
    };
    let command = owlery_gtk::cli::parse(args.iter().skip(1));
    match &command {
        owlery_gtk::cli::Command::Version => {
            println!("owlery {}", owlery_daemon::RELEASE);
            return ExitCode::SUCCESS;
        }
        owlery_gtk::cli::Command::Help => {
            println!("{}", owlery_gtk::cli::help());
            return ExitCode::SUCCESS;
        }
        owlery_gtk::cli::Command::Usage(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
        owlery_gtk::cli::Command::Open { .. } => {}
    }

    let config_file = std::env::var_os("OWLERY_SSH_CONFIG").map(PathBuf::from);

    // Both calls can change the environment. Do this before either GTK or
    // Tokio starts threads that might read it while spawning a subprocess.
    // The window runs its own ssh for host-key checks and listings, so it
    // needs the agent too. Launched from the session it already has one in
    // the environment; this is the same call the daemon makes so the two
    // cannot end up authenticating as different people.
    tracing::info!(agent = ?owlery_transport::agent::adopt(), "ssh agent");
    // Let ssh ask us for passwords. Without this a password-authenticated
    // host simply cannot be reached; with a missing helper only that path
    // is lost, so it is a log line rather than a failure to start.
    if owlery_transport::askpass::install_default() {
        tracing::info!(
            helper = ?std::env::var("SSH_ASKPASS").ok(),
            "password prompts will be answered through owlery-askpass"
        );
    } else {
        tracing::warn!(
            "owlery-askpass was not found beside this binary — key and agent \
             authentication still work, password-authenticated hosts will not"
        );
    }

    // A runtime of its own, because GTK owns the main thread and will not give
    // it up. Two worker threads: the only work on it is one `ssh` subprocess at
    // a time, and a default-sized pool here would be a pool per window.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("owlery: could not start the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let handle = runtime.handle().clone();

    // `HANDLES_COMMAND_LINE`, so that a second `owlery` — a drop on the icon
    // while the window is open, a launcher naming another host — reaches the
    // window that already exists with what it asked for. Without the flag
    // GApplication still forwards to the running instance, but as a bare
    // `activate`: the second launch's arguments were silently thrown away,
    // and `owlery prod` opened whatever the first launch had been given.
    let app = Application::builder()
        .application_id(APP_ID)
        .flags(gtk4::gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();
    // Ctrl+Q, from anywhere in any window. Every GTK application answers it
    // and Owlery did not (2026-12-09). Quitting closes windows only: the
    // daemon owns every transfer, and they carry on.
    let quit = gtk4::gio::SimpleAction::new("quit", None);
    {
        let app = app.clone();
        // Each window is asked to close, not torn down with `quit()`: a
        // password or conflict dialog answers "cancel" from its close
        // handler, and `quit()` skips that, leaving ssh waiting on a prompt
        // nobody will answer. The application ends with its last window.
        quit.connect_activate(move |_, _| {
            for window in app.windows() {
                window.close();
            }
        });
    }
    app.add_action(&quit);
    app.set_accels_for_action("app.quit", &["<Control>q"]);
    let handle_for_launch = handle.clone();
    app.connect_command_line(move |app, cmdline| {
        let args: Vec<String> = cmdline
            .arguments()
            .iter()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let owlery_gtk::cli::Command::Open { host, remote, send } = owlery_gtk::cli::parse(&args)
        else {
            // Help and usage were answered in the launching process; if one
            // arrives here it came from something that is not our own binary.
            eprintln!("{}", owlery_gtk::cli::help());
            return gtk4::glib::ExitCode::from(2u8);
        };
        // Relative paths are pinned against the *launching* process's
        // directory, which for a forwarded launch is not ours.
        let cwd = cmdline.cwd();
        let send: Vec<PathBuf> = send
            .into_iter()
            .map(|p| match (&cwd, p.is_absolute()) {
                (Some(cwd), false) => cwd.join(p),
                _ => p,
            })
            .collect();
        for missing in owlery_gtk::inbox::accept(send) {
            // To the primary's stderr, which for a forwarded launch is not the
            // terminal the user typed into; the log line is the durable copy.
            tracing::warn!(path = %missing.display(), "sent a file that does not exist");
            eprintln!(
                "owlery: {} does not exist, so it was not added",
                missing.display()
            );
        }

        if app.active_window().is_some() {
            window::warm_launch(host, owlery_gtk::window::Start::at_remote(remote));
            return gtk4::glib::ExitCode::SUCCESS;
        }

        let Some(display) = gdk::Display::default() else {
            // No display is not a crash: it is someone running the GUI over a
            // connection that cannot carry one, and they deserve a sentence
            // rather than a backtrace.
            eprintln!("owlery: no display available — is DISPLAY or WAYLAND_DISPLAY set?");
            return gtk4::glib::ExitCode::FAILURE;
        };
        // Follows the desktop's light/dark preference and repaints live when it
        // changes. Our hues either way — adopting the desktop's actual colours
        // is `DesktopTheme`, a separate mode.
        window::install_theme(&display, &handle_for_launch);
        window::present(
            app,
            handle_for_launch.clone(),
            config_file.clone(),
            host,
            owlery_gtk::window::Start::at_remote(remote),
        );
        gtk4::glib::ExitCode::SUCCESS
    });

    // The real argv, this time: with `HANDLES_COMMAND_LINE` GApplication does
    // not parse it, it forwards it — to our handler above, in whichever
    // process turns out to be the primary. argv[0] still has to be there; an
    // empty argv makes `run` return without ever calling anything, which looks
    // exactly like a window that failed to open.
    let status = app.run_with_args(&args);
    // Dropped explicitly: the runtime's worker threads outlive `run` otherwise,
    // and a lingering `ssh` child would keep the process alive after its last
    // window closed.
    drop(runtime);
    if status == glib_exit_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn glib_exit_ok() -> gtk4::glib::ExitCode {
    gtk4::glib::ExitCode::SUCCESS
}
