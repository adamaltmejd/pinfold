//! Bounded egress audit log and overflow refusal tracking.

use std::fs::File;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

use super::lock;
use crate::core::{now, rfc3339};

const MAX_LOG_BYTES: u64 = 128 * 1024 * 1024;

/// The times of a [`super::Handoff`]'s refusals the proxy has not logged yet.
pub(super) type Refusals = Arc<Mutex<Vec<u64>>>;

/// At most this many refusals wait to be logged; one more marks the
/// overflow, which fails the audit as a full log does.
pub(super) const MAX_PENDING_REFUSALS: usize = 4096;

pub(super) struct AuditState {
    pub file: Option<File>,
    pub failure: Option<oneshot::Sender<()>>,
}

/// The append lock also latches the first failure and notifies the owner.
/// The worker's exit drops the notification, which ends recording too.
pub(super) struct AuditLog {
    /// `false` for a build, which keeps no log.
    pub has_log: bool,
    pub state: Mutex<AuditState>,
}

impl AuditLog {
    /// Latch a failure no append reported, notifying the owner.
    pub(super) fn fail(&self) {
        if let Some(failure) = lock(&self.state).failure.take() {
            let _ = failure.send(());
        }
    }

    pub(super) fn failed(&self) -> bool {
        lock(&self.state).failure.is_none()
    }
}

/// Log the refusals a [`super::Handoff`] made since the last call. Only the
/// serving thread calls it.
pub(super) fn log_refused(refused: &Mutex<Vec<u64>>, log: &AuditLog) {
    if !log.has_log {
        lock(refused).clear();
        return;
    }
    let pending = std::mem::take(&mut *lock(refused));
    let overflowed = pending.len() > MAX_PENDING_REFUSALS;
    for time in pending {
        let _ = record_at(log, time, "", "refused", "connection cap", None);
    }
    if overflowed {
        log.fail();
    }
}

/// Append one decision as a JSON line. A route decision also names the
/// method, the request path and the upstream status. No header value is ever
/// written.
pub(super) fn record(
    log: &AuditLog,
    host: &str,
    decision: &str,
    reason: &str,
    route: Option<serde_json::Value>,
) -> io::Result<()> {
    record_at(log, now(), host, decision, reason, route)
}

/// [`record`] for a decision made at `time`.
fn record_at(
    log: &AuditLog,
    time: u64,
    host: &str,
    decision: &str,
    reason: &str,
    route: Option<serde_json::Value>,
) -> io::Result<()> {
    if !log.has_log {
        return Ok(());
    }
    let mut entry = serde_json::json!({
        "time": rfc3339(time as i64),
        "host": host,
        "decision": decision,
        "reason": reason,
    });
    if let (Some(entry), Some(serde_json::Value::Object(route))) = (entry.as_object_mut(), route) {
        entry.extend(route);
    }
    let mut line = entry.to_string();
    line.push('\n');
    let mut state = lock(&log.state);
    if state.failure.is_none() {
        return Err(io::Error::other("egress audit log failed"));
    }
    let written = state
        .file
        .as_mut()
        .ok_or_else(|| io::Error::other("egress audit log closed"))
        .and_then(|file| {
            // fstat the held descriptor so external size changes are observed.
            let bytes = file
                .metadata()?
                .len()
                .checked_add(line.len() as u64)
                .ok_or_else(|| io::Error::other("egress audit log size overflow"))?;
            if bytes > MAX_LOG_BYTES {
                return Err(io::Error::other("egress audit log is full"));
            }
            file.write_all(line.as_bytes())
        });
    if written.is_err() {
        if let Some(failure) = state.failure.take() {
            let _ = failure.send(());
        }
        return Err(io::Error::other("egress audit log failed"));
    }
    Ok(())
}
