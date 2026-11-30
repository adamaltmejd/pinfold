//! The end-to-end suite's one test binary: one test per row of
//! ARCHITECTURE.md's Guarantees table. It runs on macOS with VZ, through
//! scripts/run-mac-e2e.sh, or on Linux x64 with Firecracker.

// libtest starts tests in name order. The modules whose tests build their
// own small images (build, chain, clean) sort before every test that waits
// for the default image, so they run beside its build, not after it.
mod build;
mod chain;
// Row 15 needs project shares on macOS, and its owner walk reads /proc.
#[cfg(target_os = "linux")]
mod clean;
mod credentials;
mod crossing;
mod disk;
#[cfg(target_os = "linux")]
mod jail;
mod network;
mod owner;
mod privilege;
mod records;
mod sessions;
mod share;
