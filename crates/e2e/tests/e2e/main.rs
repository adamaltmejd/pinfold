//! The end-to-end suite's one test binary: one test per row of
//! `docs/guarantees.md` (indexed in `docs/ARCHITECTURE.md`).

// libtest starts tests in name order. The modules whose tests build their
// own small images (build, clean) sort before every test that waits
// for the default image, so they run beside its build, not after it.
mod build;
mod clean;
mod credentials;
mod disk;
mod network;
mod owner;
mod privilege;
mod records;
mod sessions;
mod share;
