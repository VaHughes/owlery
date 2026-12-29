// SPDX-License-Identifier: GPL-3.0-or-later

//! Fixtures shared by Owlery's integration tests.
//!
//! Lives in the workspace rather than beside one test binary because more than
//! one crate needs it: the transport tests drive a cut connection directly, and
//! the daemon tests need the same thing one layer up.

pub mod bus;
pub mod chaos;
pub mod rig;
