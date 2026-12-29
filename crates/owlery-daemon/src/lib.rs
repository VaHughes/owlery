// SPDX-License-Identifier: GPL-3.0-or-later

//! Owlery's transfer daemon, as a library.
//!
//! Split into a library and a thin binary on purpose: the GTK app is a *client* of
//! this interface, and it needs [`service::JobView`] and the bus constants to talk to
//! it. Duplicating the wire types in two crates is how they drift.

pub mod automation;
pub mod automation_service;
pub mod caller;
mod download_stage;
pub mod edit;
pub mod engine;
pub mod journal;
pub mod keyring;
pub mod limit;
pub mod queue;
pub mod rate;
pub mod remote_access;
pub mod secrets;
pub mod service;
pub mod snapshot;
pub mod sync_plan;
mod transfer_check;
pub mod vault;

/// Identifies the build in the window and in support reports, even offline.
pub const RELEASE: &str = concat!(env!("CARGO_PKG_VERSION"), " beta");

/// The well-known bus name. Matches the Flathub application id `io.owlery.Owlery`,
/// so the bus name and the app are visibly the same project.
pub const BUS_NAME: &str = "io.owlery.Daemon";
pub const OBJECT_PATH: &str = "/io/owlery/Daemon";

pub mod bridge;
pub mod commands;
pub mod history_detail;
pub mod profiles;
pub mod remote_copy;
pub mod sandbox;

/// One path component that stays inside its folder. Names come from servers
/// and saved plans, and every tree walk refuses anything else.
pub(crate) fn safe_component(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}
