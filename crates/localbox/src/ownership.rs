//! Which model servers LocalBox started itself.
//!
//! `localbox stop` must end what LocalBox launched, not every `llama-server` on
//! the machine: a server someone started by hand is not ours to kill. A launch
//! therefore leaves one small record per server process under
//! `~/.local-llm/state/launched/`, and a stop only ends a process that still
//! matches its record.
//!
//! A record is the PID, the port and the process start time. The start time is
//! the identity check: a PID the operating system has since handed to another
//! program has a different start time, so it never counts as ours. When a
//! record cannot be read or the start time cannot be found, the process is
//! treated as not ours — a stop errs towards leaving a server running.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One server process a launch started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRecord {
    pub pid: u32,
    pub port: u16,
    /// Process start time in seconds since the epoch, as the OS reports it.
    pub started_at: u64,
}

/// Where the launch records live.
#[must_use]
pub fn launched_dir(home: &Path) -> PathBuf {
    home.join(".local-llm").join("state").join("launched")
}

fn record_path(home: &Path, pid: u32) -> PathBuf {
    launched_dir(home).join(format!("{pid}.json"))
}

/// The start time of a running process, when it can be read.
fn start_time_of(pid: u32) -> Option<u64> {
    let target = sysinfo::Pid::from_u32(pid);
    let mut system = sysinfo::System::new();
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[target]), true);
    system.process(target).map(sysinfo::Process::start_time)
}

/// Record that this launch started the server process `pid` on `port`.
///
/// Best effort, like the other state files: a launch that cannot write its
/// record still serves; the server is then treated as not started by LocalBox.
pub fn record_launch(home: &Path, pid: u32, port: u16) {
    let Some(started_at) = start_time_of(pid) else {
        return;
    };
    let record = LaunchRecord {
        pid,
        port,
        started_at,
    };
    let dir = launched_dir(home);
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    if let Ok(json) = serde_json::to_string_pretty(&record) {
        let _ = std::fs::write(record_path(home, pid), json);
    }
}

/// Every readable launch record. An unreadable file is skipped, never fatal.
#[must_use]
pub fn read_records(home: &Path) -> Vec<LaunchRecord> {
    let Ok(entries) = std::fs::read_dir(launched_dir(home)) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
        .filter_map(|raw| serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok())
        .collect()
}

/// Drop the record of `pid`, once its process has been stopped.
pub fn forget(home: &Path, pid: u32) {
    let _ = std::fs::remove_file(record_path(home, pid));
}

/// Whether the process `pid` started at `started_at` is one a record names.
///
/// One second of slack: the start time is whole seconds, and the record and
/// the later scan read it from separate process-table refreshes.
#[must_use]
pub fn is_launched(records: &[LaunchRecord], pid: u32, started_at: u64) -> bool {
    records
        .iter()
        .any(|record| record.pid == pid && record.started_at.abs_diff(started_at) <= 1)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn record(pid: u32, started_at: u64) -> LaunchRecord {
        LaunchRecord {
            pid,
            port: 8081,
            started_at,
        }
    }

    #[test]
    fn a_process_is_ours_only_when_pid_and_start_time_both_match() {
        let records = [record(10, 1_000)];
        assert!(is_launched(&records, 10, 1_000));
        assert!(is_launched(&records, 10, 1_001));
        // The same PID started later is a different program.
        assert!(!is_launched(&records, 10, 2_000));
        assert!(!is_launched(&records, 11, 1_000));
        assert!(!is_launched(&[], 10, 1_000));
    }

    #[test]
    fn a_launch_record_round_trips_through_its_file() {
        let home = tempfile::tempdir().unwrap();
        let me = std::process::id();
        record_launch(home.path(), me, 8081);
        let records = read_records(home.path());
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].pid, me);
        assert_eq!(records[0].port, 8081);
        assert!(is_launched(&records, me, start_time_of(me).unwrap()));
        forget(home.path(), me);
        assert!(read_records(home.path()).is_empty());
    }

    #[test]
    fn an_unreadable_record_is_skipped() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(launched_dir(home.path())).unwrap();
        std::fs::write(launched_dir(home.path()).join("7.json"), "not json").unwrap();
        assert!(read_records(home.path()).is_empty());
    }
}
