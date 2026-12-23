//! Bounded egress audit log.

use std::fs::File;
use std::io::{self, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::oneshot;

use super::lock;
use crate::core::{now, rfc3339};

const MAX_LOG_BYTES: u64 = 128 * 1024 * 1024;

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

/// Log the refusals a [`super::Handoff`] made since the last call.
pub(super) fn log_refused(refused: &AtomicU64, log: &AuditLog) {
    for _ in 0..refused.swap(0, Ordering::Relaxed) {
        if record(log, "", "refused", "connection cap", None).is_err() {
            break;
        }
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
    if !log.has_log {
        return Ok(());
    }
    let mut entry = serde_json::json!({
        "time": rfc3339(now() as i64),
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
    let written = state.file.as_mut().is_some_and(|file| {
        // fstat the held descriptor so external size changes are observed.
        file.metadata()
            .ok()
            .and_then(|meta| meta.len().checked_add(line.len() as u64))
            .is_some_and(|bytes| bytes <= MAX_LOG_BYTES)
            && file.write_all(line.as_bytes()).is_ok()
    });
    if !written {
        if let Some(failure) = state.failure.take() {
            let _ = failure.send(());
        }
        return Err(io::Error::other("egress audit log failed"));
    }
    Ok(())
}
