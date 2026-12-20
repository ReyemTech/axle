//! Shared, private threshold-crossing state for the hook and bridge.
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::service::autonomy::limits::{UsageWarningSnapshot, UsageWarningWindow};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    observed: i128,
    delivered: bool,
    below: bool,
    reservation: Option<String>,
    reserved_at: Option<i128>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    entries: HashMap<String, Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub crossing_id: String,
    pub token: String,
    pub window: UsageWarningWindow,
}

fn lock_path(path: &Path) -> PathBuf {
    path.with_extension("usage-warnings.lock")
}

fn locked<T>(path: &Path, f: impl FnOnce(&mut State) -> std::io::Result<T>) -> std::io::Result<T> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing parent"))?;
    std::fs::create_dir_all(parent)?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path(path))?;
    // SAFETY: flock operates on this open lock-file descriptor.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut state = if path.exists() {
        let mut bytes = Vec::new();
        File::open(path)?.read_to_end(&mut bytes)?;
        serde_json::from_slice(&bytes).map_err(std::io::Error::other)?
    } else {
        State::default()
    };
    let result = f(&mut state)?;
    crate::bridge::session_file::write_private_json(path, &state)?;
    // SAFETY: this descriptor holds the exclusive flock acquired above.
    let _ = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
    Ok(result)
}

/// Reserve fresh above-threshold windows and update low readings for rearming.
pub fn reserve(path: &Path, snapshot: &UsageWarningSnapshot) -> std::io::Result<Vec<Reservation>> {
    let now = time::OffsetDateTime::now_utc().unix_timestamp_nanos();
    locked(path, |state| {
        let mut out = Vec::new();
        for window in &snapshot.windows {
            let id = &window.crossing_id;
            let observed = window.observed_at.unix_timestamp_nanos();
            let entry = state.entries.entry(id.clone()).or_insert(Entry {
                observed: i128::MIN,
                delivered: false,
                below: false,
                reservation: None,
                reserved_at: None,
            });
            if observed < entry.observed {
                continue;
            }
            if observed > entry.observed {
                entry.observed = observed;
                if !window.above_threshold {
                    entry.delivered = false;
                    entry.below = true;
                    entry.reservation = None;
                    entry.reserved_at = None;
                    continue;
                }
                entry.below = false;
            } else if !window.above_threshold || entry.below {
                continue;
            }
            if entry.reserved_at.is_some_and(|at| {
                now.saturating_sub(at) > time::Duration::seconds(30).whole_nanoseconds()
            }) {
                entry.reservation = None;
                entry.reserved_at = None;
            }
            if entry.delivered || entry.reservation.is_some() {
                continue;
            }
            let token = uuid::Uuid::now_v7().to_string();
            entry.reservation = Some(token.clone());
            entry.reserved_at = Some(now);
            out.push(Reservation {
                crossing_id: id.clone(),
                token,
                window: window.clone(),
            });
        }
        state.entries.retain(|_, e| {
            e.observed == i128::MIN
                || now.saturating_sub(e.observed) < time::Duration::days(8).whole_nanoseconds()
        });
        Ok(out)
    })
}

/// Commit a reservation after the complete notice is emitted, or release it on failure.
pub fn finish(path: &Path, reservations: &[Reservation], emitted: bool) -> std::io::Result<()> {
    locked(path, |state| {
        for reservation in reservations {
            if let Some(entry) = state.entries.get_mut(&reservation.crossing_id)
                && entry.reservation.as_deref() == Some(&reservation.token)
            {
                entry.reservation = None;
                entry.reserved_at = None;
                if emitted {
                    entry.delivered = true;
                }
            }
        }
        Ok(())
    })
}

/// Short warning line shared by hook and bridge notices.
pub fn line(snapshot: &UsageWarningSnapshot, reservations: &[Reservation]) -> Option<String> {
    if reservations.is_empty() {
        return None;
    }
    let windows = reservations
        .iter()
        .map(|r| {
            let mut part = format!("{} at {}%", r.window.kind.label(), r.window.used_percent);
            if let Some(reset) = &r.window.reset_local_time {
                part.push_str(&format!(", resets {reset}"));
            }
            part
        })
        .collect::<Vec<_>>()
        .join(" · ");
    Some(format!("Usage warning: {} {windows}.", snapshot.label))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::autonomy::limits::WindowKind;

    fn fixture() -> (PathBuf, UsageWarningSnapshot) {
        let dir = std::env::temp_dir().join(format!("axl-warning-test-{}", uuid::Uuid::now_v7()));
        let path = dir.join("1.session.usage-warnings.json");
        let snapshot = UsageWarningSnapshot {
            label: "Claude (host)".into(),
            threshold_percent: 80,
            windows: vec![UsageWarningWindow {
                kind: WindowKind::FiveHour,
                used_percent: 85,
                observed_at: time::OffsetDateTime::now_utc(),
                resets_at: None,
                reset_local_time: None,
                above_threshold: true,
                crossing_id: "opaque".into(),
            }],
        };
        (path, snapshot)
    }

    #[test]
    fn crossing_is_reserved_once_and_retry_releases() {
        let (path, snapshot) = fixture();
        let first = reserve(&path, &snapshot).unwrap();
        assert_eq!(first.len(), 1);
        assert!(reserve(&path, &snapshot).unwrap().is_empty());
        finish(&path, &first, false).unwrap();
        let retry = reserve(&path, &snapshot).unwrap();
        assert_eq!(retry.len(), 1);
        finish(&path, &retry, true).unwrap();
        assert!(reserve(&path, &snapshot).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn concurrent_hook_and_bridge_reservations_have_one_winner() {
        let (path, snapshot) = fixture();
        let p1 = path.clone();
        let s1 = snapshot.clone();
        let a = std::thread::spawn(move || reserve(&p1, &s1).unwrap());
        let p2 = path.clone();
        let b = std::thread::spawn(move || reserve(&p2, &snapshot).unwrap());
        let total = a.join().unwrap().len() + b.join().unwrap().len();
        assert_eq!(total, 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn newer_low_rearms_but_out_of_order_low_does_not() {
        let (path, mut snapshot) = fixture();
        let first = reserve(&path, &snapshot).unwrap();
        finish(&path, &first, true).unwrap();
        snapshot.windows[0].observed_at += time::Duration::seconds(1);
        snapshot.windows[0].above_threshold = false;
        assert!(reserve(&path, &snapshot).unwrap().is_empty());
        snapshot.windows[0].observed_at -= time::Duration::seconds(2);
        snapshot.windows[0].above_threshold = true;
        assert!(reserve(&path, &snapshot).unwrap().is_empty());
        snapshot.windows[0].observed_at += time::Duration::seconds(2);
        assert!(
            reserve(&path, &snapshot).unwrap().is_empty(),
            "same-time high is not a newer crossing"
        );
        snapshot.windows[0].observed_at += time::Duration::seconds(1);
        assert_eq!(reserve(&path, &snapshot).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
