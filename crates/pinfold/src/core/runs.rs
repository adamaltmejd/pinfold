//! Run records: a run's launch record, terminal record and egress log, kept
//! in `runs/<run_id>/` past the box's teardown. The queries read only that
//! directory: no lock, no runtime client.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

use crate::core::{now, ownership, rfc3339, write_atomic};
use crate::dirs;

pub const EGRESS_LOG: &str = "egress.jsonl";
const LAUNCH: &str = "launch.json";
const TERMINAL: &str = "terminal.json";
const TEARDOWN: &str = "teardown.json";
/// The bound on a record, an events line and an events page.
const LIMIT_BYTES: usize = 64 << 10;
pub const MAX_EVENTS: usize = 100;
const INACTIVE_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const INACTIVE_QUOTA: u64 = 128 << 20;

/// A run id is a generation: 64 lowercase hex characters.
pub fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn dir(run_id: &str) -> io::Result<PathBuf> {
    debug_assert!(valid_id(run_id));
    Ok(dirs::runs_dir()?.join(run_id))
}

/// The run's egress log path.
pub fn egress_log(run_id: &str) -> io::Result<PathBuf> {
    Ok(dir(run_id)?.join(EGRESS_LOG))
}

/// Make the run's directory, 0700, refusing a symlink at `runs/` or the run.
pub fn create(run_id: &str) -> io::Result<()> {
    let runs = dirs::runs_dir()?;
    fs::create_dir_all(runs.parent().expect("runs has a parent"))?;
    match fs::DirBuilder::new().mode(0o700).create(&runs) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(&runs)?.is_dir() {
                let message = format!("{} is not a directory", runs.display());
                return Err(io::Error::other(message));
            }
        }
        Err(error) => return Err(error),
    }
    fs::DirBuilder::new().mode(0o700).create(dir(run_id)?)
}

/// Open the egress log for append, 0600, following no symlink.
pub fn open_log(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)
}

/// Remove a run that never reached ready. A missing run is removed.
pub fn remove(run_id: &str) -> io::Result<()> {
    crate::core::absent_ok(fs::remove_dir_all(dir(run_id)?))
}

fn write(run_id: &str, name: &str, record: &serde_json::Value) -> io::Result<()> {
    write_atomic(&dir(run_id)?.join(name), record.to_string().as_bytes())
}

/// Write the launch record. `record` holds every field but `run_id` and
/// `time`, built from values the box spec carries or `ready` prints.
pub fn write_launch(run_id: &str, mut record: serde_json::Value) -> io::Result<()> {
    record["run_id"] = run_id.into();
    record["time"] = rfc3339(now() as i64).into();
    write(run_id, LAUNCH, &record)
        .map_err(|error| io::Error::new(error.kind(), format!("launch record: {error}")))
}

/// How a run ended: the `down` line's reason and detail, or pi's
/// `sessions-ended`.
pub struct Terminal {
    pub reason: &'static str,
    pub detail: Option<String>,
}

/// Write the terminal record. A failure is reported, never returned: it
/// changes neither `down` nor the exit code.
pub fn write_terminal(run_id: &str, terminal: &Terminal) {
    let record = serde_json::json!({
        "run_id": run_id,
        "time": rfc3339(now() as i64),
        "reason": terminal.reason,
        "detail": terminal.detail,
    });
    if let Err(error) = write(run_id, TERMINAL, &record) {
        eprintln!("pinfold: terminal record: {error}");
    }
}

/// Record an unsuccessful cleanup attempt, without claiming the box ended.
pub fn write_teardown_failure(run_id: &str) {
    if !dir(run_id)
        .ok()
        .and_then(|dir| fs::symlink_metadata(dir.join(LAUNCH)).ok())
        .is_some_and(|metadata| metadata.is_file())
    {
        return;
    }
    let record = serde_json::json!({ "run_id": run_id, "time": rfc3339(now() as i64), "reason": "teardown-failed" });
    if let Err(error) = write(run_id, TEARDOWN, &record) {
        eprintln!("pinfold: teardown record: {error}");
    }
}

/// A record's state and its value: `available` with the object, or
/// `unavailable` for a file that is unreadable, malformed, or over the bound.
/// `None` when the file is absent.
fn read_record(dir: &Path, name: &str) -> Option<(&'static str, serde_json::Value)> {
    let file = match File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(dir.join(name))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some(("unavailable", serde_json::Value::Null)),
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Some(("unavailable", serde_json::Value::Null));
    }
    let mut bytes = Vec::new();
    let parsed = file
        .take(LIMIT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()
        .filter(|&read| read <= LIMIT_BYTES)
        .and_then(|_| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .filter(serde_json::Value::is_object);
    Some(match parsed {
        Some(record) => ("available", record),
        None => ("unavailable", serde_json::Value::Null),
    })
}

/// The recorded profile is the owner’s selection, even for an explicit image.
pub(crate) fn launch_profile(run_id: &str, box_name: &str) -> Option<String> {
    let (_, launch) = Records::read(run_id).ok()??.launch?;
    if launch["run_id"].as_str()? != run_id || launch["box"].as_str()? != box_name {
        return None;
    }
    let profile = launch["profile"].as_str()?;
    crate::core::profile::check_name("profile", profile).ok()?;
    Some(profile.to_owned())
}

/// A run's directory and its launch record, read once per query.
struct Records {
    dir: PathBuf,
    launch: Option<(&'static str, serde_json::Value)>,
}

impl Records {
    /// `None` for a run with no records.
    fn read(run_id: &str) -> io::Result<Option<Records>> {
        let dir = dir(run_id)?;
        match fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let launch = read_record(&dir, LAUNCH);
        Ok(Some(Records { dir, launch }))
    }

    fn no_egress(&self) -> bool {
        matches!(&self.launch, Some(("available", record)) if record["egress"].is_null())
    }

    fn log(&self) -> io::Result<Option<File>> {
        match File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(self.dir.join(EGRESS_LOG))
        {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// `box inspect`: the run's records and its log's state. `None` for a run
/// with no records.
pub fn inspect(run_id: &str) -> io::Result<Option<serde_json::Value>> {
    let Some(records) = Records::read(run_id)? else {
        return Ok(None);
    };
    let terminal = read_record(&records.dir, TERMINAL);
    let teardown = read_record(&records.dir, TEARDOWN);
    let log = records.log().ok().flatten();
    if records.launch.is_none() && terminal.is_none() && log.is_none() && teardown.is_none() {
        return Ok(None);
    }
    let state = |record: Option<(&str, serde_json::Value)>, absent: &str| match record {
        Some((state, record)) => serde_json::json!({ "state": state, "record": record }),
        None => serde_json::json!({ "state": absent, "record": null }),
    };
    let egress_log = if records.no_egress() {
        serde_json::json!({ "state": "not-applicable", "path": null, "bytes": null })
    } else {
        match log.as_ref().map(File::metadata) {
            Some(Ok(metadata)) => serde_json::json!({
                "state": "available",
                "path": records.dir.join(EGRESS_LOG).to_str(),
                "bytes": metadata.len(),
            }),
            _ => serde_json::json!({ "state": "unavailable", "path": null, "bytes": null }),
        }
    };
    let mut result = serde_json::json!({
        "run_id": run_id,
        "launch": state(records.launch, "unavailable"),
        "terminal": state(terminal, "not-observed"),
        "egress_log": egress_log,
    });
    if teardown.is_some() {
        result["teardown"] = state(teardown, "not-observed");
    }
    Ok(Some(result))
}

/// An `events` position: a byte offset in one run's log. The run's prefix
/// makes another run's cursor a malformed argument.
pub struct Cursor(pub u64);

impl Cursor {
    pub fn parse(run_id: &str, cursor: &str) -> Option<Cursor> {
        let (offset, run) = cursor.split_once('-')?;
        (run == &run_id[..16] && offset.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| offset.parse().ok().map(Cursor))
            .flatten()
    }

    fn format(&self, run_id: &str) -> String {
        format!("{}-{}", self.0, &run_id[..16])
    }
}

/// The newest run id with an egress log recorded for `project_id`, if any.
pub fn latest_for_project(project_id: &str) -> io::Result<Option<String>> {
    let mut best: Option<(String, Option<std::time::SystemTime>, String)> = None;
    for entry in dirs::entries(&dirs::runs_dir()?)? {
        let path = entry.path();
        let Some(run_id) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !valid_id(run_id) || !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(("available", launch)) = read_record(&path, LAUNCH) else {
            continue;
        };
        if launch["labels"]["dev.pinfold.project"].as_str() != Some(project_id)
            || launch["egress"].is_null()
        {
            continue;
        }
        let time = launch["time"].as_str().unwrap_or_default().to_string();
        let mtime = fs::symlink_metadata(path.join(LAUNCH))
            .ok()
            .and_then(|metadata| metadata.modified().ok());
        let candidate = (time, mtime, run_id.to_string());
        if best.as_ref().is_none_or(|current| candidate > *current) {
            best = Some(candidate);
        }
    }
    Ok(best.map(|(_, _, run_id)| run_id))
}

/// `box events`: the log's complete lines after `after`, at most `limit`
/// and [`LIMIT_BYTES`]. `None` for a run with no records.
pub fn events(
    run_id: &str,
    limit: usize,
    after: Option<Cursor>,
) -> io::Result<Option<serde_json::Value>> {
    let Some(records) = Records::read(run_id)? else {
        return Ok(None);
    };
    let page = |state: &str, events: Vec<serde_json::Value>, next: Option<u64>, more: bool| {
        serde_json::json!({
            "run_id": run_id,
            "state": state,
            "events": events,
            "next": next.map(|offset| Cursor(offset).format(run_id)),
            "more": more,
        })
    };
    if records.no_egress() {
        return Ok(Some(page("not-applicable", Vec::new(), None, false)));
    }
    let log = match records.log() {
        Ok(Some(log)) => log,
        Ok(None) if records.launch.is_none() => return Ok(None),
        _ => return Ok(Some(page("unavailable", Vec::new(), None, false))),
    };
    let mut offset = after.map_or(0, |cursor| cursor.0);
    let mut reader = BufReader::new(log);
    if reader.seek(SeekFrom::Start(offset)).is_err() {
        return Ok(Some(page("unavailable", Vec::new(), None, false)));
    }
    let (mut events, mut bytes, mut more) = (Vec::new(), 0, false);
    loop {
        let (event, consumed) = match next_event(&mut reader) {
            Ok(Some(item)) => item,
            Ok(None) => break,
            Err(_) => return Ok(Some(page("unavailable", Vec::new(), None, false))),
        };
        let size = event.to_string().len();
        if events.len() == limit || (!events.is_empty() && bytes + size > LIMIT_BYTES) {
            more = true;
            break;
        }
        events.push(event);
        bytes += size;
        offset += consumed;
    }
    let next = (!events.is_empty()).then_some(offset);
    Ok(Some(page("available", events, next, more)))
}

/// `box events --follow`: stream complete egress-log lines as JSON lines
/// `{"next":CURSOR,"event":{…}}` from `after` until `terminal.json` appears,
/// the run is no longer live, or stdout closes. `None` for a run with no records.
pub fn follow_events(run_id: &str, after: Option<Cursor>) -> io::Result<Option<()>> {
    let mut stdout = io::stdout();
    follow_events_with(run_id, after, |cursor, event| {
        let record = serde_json::json!({
            "next": cursor,
            "event": event,
        });
        writeln!(stdout, "{record}")?;
        stdout.flush()
    })
}

/// Stream complete egress-log lines from `after` to `emit`, returning `Ok(Some(()))`
/// when `terminal.json` appears, the run's box ends, `emit` hits `BrokenPipe`,
/// or stdout closes. `None` for a run with no records.
pub fn follow_events_with(
    run_id: &str,
    after: Option<Cursor>,
    mut emit: impl FnMut(&str, &serde_json::Value) -> io::Result<()>,
) -> io::Result<Option<()>> {
    let Some(records) = Records::read(run_id)? else {
        return Ok(None);
    };
    if records.no_egress() {
        return Ok(Some(()));
    }
    let log = match records.log() {
        Ok(Some(log)) => log,
        Ok(None) if records.launch.is_none() => return Ok(None),
        _ => {
            return Err(io::Error::other(format!(
                "egress log for run {run_id:?} is unavailable"
            )));
        }
    };
    let mut offset = after.map_or(0, |cursor| cursor.0);
    let mut reader = BufReader::new(log);
    let stdout = io::stdout();
    let mut done_once = false;
    loop {
        reader.seek(SeekFrom::Start(offset))?;
        while let Some((event, consumed)) = next_event(&mut reader)? {
            offset += consumed;
            let cursor = Cursor(offset).format(run_id);
            match emit(&cursor, &event) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(Some(())),
                Err(error) => return Err(error),
            }
        }
        if done_once {
            return Ok(Some(()));
        }
        let ended = fs::symlink_metadata(records.dir.join(TERMINAL)).is_ok()
            || !launched_box_alive(&records.dir, run_id);
        if ended {
            // One final drain after observing the terminal record or run exit.
            done_once = true;
            continue;
        }
        let mut fds = [PollFd::new(stdout.as_fd(), PollFlags::empty())];
        match poll(&mut fds, PollTimeout::from(50u16)) {
            Ok(0) | Err(nix::errno::Errno::EINTR) => {}
            Ok(_)
                if fds[0].revents().is_some_and(|flags| {
                    flags.intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL)
                }) =>
            {
                return Ok(Some(()));
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// The next complete event line as `(event, bytes_consumed)`, or `None` at
/// EOF or before an incomplete final line. An oversized or non-object line is
/// read through to its newline and returned as `{"unreadable":true}`.
fn next_event(reader: &mut impl BufRead) -> io::Result<Option<(serde_json::Value, u64)>> {
    let mut text = Vec::new();
    let mut consumed = 0u64;
    let mut oversized = false;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(None);
        }
        let (chunk, done) = match buffer.iter().position(|&byte| byte == b'\n') {
            Some(end) => (&buffer[..end], Some(end + 1)),
            None => (buffer, None),
        };
        if !oversized {
            text.extend_from_slice(chunk);
            if text.len() > LIMIT_BYTES {
                oversized = true;
                text = Vec::new();
            }
        }
        let used = done.unwrap_or(buffer.len());
        consumed += used as u64;
        reader.consume(used);
        if done.is_some() {
            let event = (!oversized)
                .then(|| serde_json::from_slice::<serde_json::Value>(&text).ok())
                .flatten()
                .filter(serde_json::Value::is_object)
                .unwrap_or_else(|| serde_json::json!({ "unreadable": true }));
            return Ok(Some((event, consumed)));
        }
    }
}

/// The run directories maintenance removes: inactive runs whose newest file
/// is older than 14 days, then the oldest inactive runs while the inactive
/// rest exceed 128 MiB. A run is live while its generation owns its name's
/// lifetime lock.
pub fn retired() -> io::Result<Vec<PathBuf>> {
    let mut retired = Vec::new();
    let records = ownership::records()?;
    let live: BTreeSet<&str> = records
        .iter()
        .filter(|record| ownership::name_alive(&record.name).unwrap_or(true))
        .map(|record| record.generation.as_str())
        .collect();
    let mut inactive = Vec::new();
    for entry in dirs::entries(&dirs::runs_dir()?)? {
        let path = entry.path();
        let Some(run_id) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !valid_id(run_id) || !entry.file_type()?.is_dir() || live.contains(run_id) {
            continue;
        }
        if launched_box_alive(&path, run_id) {
            continue;
        }
        let measured = (|| -> io::Result<_> {
            let (mut newest, mut bytes) = (None, 0);
            for file in dirs::entries(&path)? {
                let metadata = file.metadata()?;
                newest = newest.max(Some(metadata.modified()?));
                bytes += metadata.len();
            }
            // An empty run, from an owner killed while starting, ages by
            // its directory.
            let newest = match newest {
                Some(newest) => newest,
                None => entry.metadata()?.modified()?,
            };
            Ok((newest, bytes))
        })();
        // A concurrent pass removed the run, or a starting run renamed its
        // staged record.
        let (newest, bytes) = match measured {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            measured => measured?,
        };
        inactive.push((newest, bytes, path));
    }
    inactive.sort_by_key(|(newest, ..)| *newest);
    let mut kept: u64 = inactive.iter().map(|(_, bytes, _)| bytes).sum();
    for (newest, bytes, path) in inactive {
        let old = newest.elapsed().is_ok_and(|age| age > INACTIVE_AGE);
        if old || kept > INACTIVE_QUOTA {
            kept -= bytes;
            retired.push(path);
        }
    }
    Ok(retired)
}

/// Whether the launch record's box name is held while no other generation
/// is published for it: an owner between removing its ownership record and
/// exiting still holds the lock, and its run is still live.
fn launched_box_alive(dir: &Path, run_id: &str) -> bool {
    let Some(("available", launch)) = read_record(dir, LAUNCH) else {
        return false;
    };
    let Some(name) = launch["box"].as_str() else {
        return false;
    };
    ownership::name_alive(name).unwrap_or(true)
        && ownership::record(name).map_or(true, |record| {
            record.is_none_or(|record| record.generation == run_id)
        })
}
