//! Session directories, their limits and their names.
use std::{
    collections::HashSet,
    fs::{self, DirBuilder, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::{EVENTS, FLAGGED, FRAMES};

/// Frames this long before a bookmark belong to the flagged action.
const FLAG_WINDOW: Duration = Duration::from_secs(120);

fn civil(time: SystemTime) -> (u64, u64, u64, u64, u32) {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since.as_secs();
    // March-based 400-year eras, as in the telemetry ledger.
    let days = seconds / 86_400 + 719_468;
    let day = days % 146_097;
    let y = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let ordinal = day - (365 * y + y / 4 - y / 100);
    let m = (5 * ordinal + 2) / 153;
    let date = ordinal - (153 * m + 2) / 5 + 1;
    let month = (m + 2) % 12 + 1;
    let year = days / 146_097 * 400 + y + u64::from(month <= 2);
    (year, month, date, seconds % 86_400, since.subsec_millis())
}

pub(super) fn utc(time: SystemTime) -> String {
    let (year, month, day, s, millis) = civil(time);
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{millis:03}Z")
}

/// Names sort by start time.
pub(super) fn session_id(time: SystemTime) -> String {
    let (year, month, day, s, _) = civil(time);
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    let unique = uuid::Uuid::new_v4().simple().to_string();
    format!(
        "{year:04}{month:02}{day:02}-{h:02}{m:02}{s:02}-{}",
        &unique[..8]
    )
}

/// Only directories created by the recorder may ever be read or removed.
pub(super) fn is_session(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 24
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 | 15 => *b == b'-',
            0..15 => b.is_ascii_digit(),
            _ => b.is_ascii_hexdigit(),
        })
}

pub(super) fn private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(dir)
}

pub(super) fn private_file(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);
    options
}

/// Sessions in `root`, oldest first.
pub(super) fn sessions(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        // A link could point anywhere.
        if entry.file_type()?.is_dir() && entry.file_name().to_str().is_some_and(is_session) {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

struct Frame {
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
}

fn files(dir: &Path) -> Vec<Frame> {
    let mut frames: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(fs::Metadata::is_file)?;
            Some(Frame {
                path: entry.path(),
                bytes: meta.len(),
                modified: meta.modified().unwrap_or(UNIX_EPOCH),
            })
        })
        .collect();
    frames.sort_by(|a, b| a.path.cmp(&b.path));
    frames
}

pub(super) struct Limits {
    pub max_bytes: u64,
    pub retention: Duration,
}

/// Remove expired sessions, then the oldest data until everything fits.
/// Flagged sessions stay. Returns the remaining size, which can exceed the
/// limit if only protected data is left.
pub(super) fn prune(
    current: &Path,
    limits: &Limits,
    flags: &[SystemTime],
    now: SystemTime,
) -> io::Result<u64> {
    let root = current.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut total = 0;
    let mut removable = Vec::new();
    for session in sessions(root)? {
        let events = files(&session);
        let bytes: u64 = events
            .iter()
            .chain(&files(&session.join(FRAMES)))
            .map(|f| f.bytes)
            .sum();
        let flagged = events.iter().any(|f| f.path.ends_with(FLAGGED));
        if session == current || flagged {
            total += bytes;
            continue;
        }
        let expired = events
            .iter()
            .find(|f| f.path.ends_with(EVENTS))
            .and_then(|f| now.duration_since(f.modified).ok())
            .is_some_and(|age| age > limits.retention);
        if expired && fs::remove_dir_all(&session).is_ok() {
            continue;
        }
        total += bytes;
        removable.push((session, bytes));
    }
    for (session, bytes) in removable {
        if total <= limits.max_bytes {
            return Ok(total);
        }
        if fs::remove_dir_all(session).is_ok() {
            total -= bytes;
        }
    }
    // A resident session can outgrow the limit on its own.
    let protected = |frame: &Frame| {
        flags.iter().any(|flag| {
            frame.modified <= *flag + Duration::from_secs(10)
                && frame.modified + FLAG_WINDOW >= *flag
        })
    };
    for frame in files(&current.join(FRAMES)) {
        if total <= limits.max_bytes {
            break;
        }
        if !protected(&frame) && fs::remove_file(&frame.path).is_ok() {
            total -= frame.bytes;
        }
    }
    Ok(total)
}

/// The requested session, or the most recent one.
pub(super) fn find(root: &Path, id: Option<&str>) -> Result<PathBuf, String> {
    let all = sessions(root).unwrap_or_default();
    let Some(id) = id else {
        return all.into_iter().next_back().ok_or_else(|| {
            format!(
                "No flight sessions in {}. Set `enabled = true` under [flight] and restart DeskDive.",
                root.display()
            )
        });
    };
    let named: HashSet<PathBuf> = all
        .into_iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == id || (id.len() >= 4 && name.contains(id)))
        })
        .collect();
    let mut named = named.into_iter();
    match (named.next(), named.next()) {
        (Some(path), None) => Ok(path),
        (Some(_), Some(_)) => Err(format!("More than one flight session matches {id:?}")),
        _ => Err(format!("No flight session {id:?}")),
    }
}
