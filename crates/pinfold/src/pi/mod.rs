//! The pi layer: project configuration, per-project state and disks, and box
//! launch.

pub mod config;
pub mod context;
pub(crate) mod home;
pub mod launch;
pub(crate) mod rex;
pub mod state;

pub(crate) mod session;
pub(crate) mod session_snapshot;
pub(crate) mod session_wire;
