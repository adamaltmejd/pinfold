//! The pi layer: project configuration, per-project state and disks, and box
//! launch.

pub mod config;
pub(crate) mod home;
pub(crate) mod host_space;
pub mod launch;
pub(crate) mod rex;
pub mod state;

pub(crate) mod session;
pub(crate) mod session_snapshot;
pub(crate) mod session_wire;
