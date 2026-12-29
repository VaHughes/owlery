// SPDX-License-Identifier: GPL-3.0-or-later

//! Owlery's GTK4 application.
//!
//! The layering here mirrors `owlery-theme`'s, for the same reason: everything
//! that makes a decision is pure and tested ([`hostkey_view`]), and the module
//! that touches GTK ([`window`]) is a renderer thin enough that reading it is
//! the only verification it needs. If a `match` on a verdict ever appears in
//! `window`, it has escaped from the wrong side of the seam.
//!
//! Exposed as a library rather than living entirely in `main.rs` so the pure
//! half is reachable from `cargo test` without a display, which is where all of
//! this crate's tests run.

pub mod appearance;
pub mod automation;
pub mod automation_view;
pub mod bookmarks;
pub mod browse_view;
pub mod browser;
pub mod bus;
pub mod cli;
pub mod compare;
pub mod confirm;
pub mod conflict;
pub mod conflict_view;
pub mod connect;
pub mod connect_view;
pub mod dialog;
pub mod drag;
pub mod edit;
pub mod edit_view;
pub mod files;
pub mod files_view;
pub mod hints_view;
pub mod history;
pub mod history_view;
pub mod hostkey_view;
pub mod import;
pub mod import_dialog;
pub mod inbox;
pub mod keymap;
pub mod keys;
pub mod local;
pub mod measure;
pub mod name_prompt;
pub mod path_bar;
pub mod plaintext;
pub mod properties;
pub mod queue;
pub mod queue_view;
pub mod secret_view;
pub mod secrets;
pub mod settings;
pub mod sync;
pub mod sync_browse;
pub mod sync_dialog;
pub mod tabs;
pub mod tabs_view;
pub mod transfer_plan;
pub mod window;
pub mod window_size;
pub mod workspace;

pub use browse_view::Listing;
pub use hostkey_view::View;

mod agent_bridge;
mod agent_review;
mod bandwidth;
mod cloud_site;
mod history_detail;
mod remote_copy;
