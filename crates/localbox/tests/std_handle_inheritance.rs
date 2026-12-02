//! A model server LocalBox leaves running must not hold its caller's pipe open.
//!
//! The caller of `localbox serve | tee log` reads LocalBox's stdout to its end.
//! Windows hands a child every inheritable handle, so the server would keep that
//! pipe open until it exits unless LocalBox clears the inherit flag on its own
//! standard handles first. The server here is a stand-in (`ping`) started
//! through the same `spawn_detached` LocalBox uses, with its output in a log.
#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const ROLE: &str = "LOCALBOX_INHERIT_TEST_ROLE";

/// Run inside the re-executed test binary: optionally clear the inherit flags,
/// start a long-lived stand-in server with its output in a log file, print its
/// PID and exit.
fn act_as_localbox(clear: bool) {
    if clear {
        localbox::std_handles::keep_std_handles_from_children().unwrap();
    }
    // A child given the standard streams explicitly (an agent, a shell step)
    // must still write to them after the flags are cleared.
    let shown = Command::new("cmd")
        .args(["/C", "echo inherited-ok"])
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .unwrap();
    assert!(shown.success());
    let dir = tempfile::tempdir().unwrap();
    let args: Vec<String> = ["-n", "30", "127.0.0.1"].map(String::from).to_vec();
    let server = localx_llama_runtime::spawn::spawn_detached(
        "ping",
        &args,
        None,
        Some(&dir.path().join("server.log")),
    )
    .unwrap();
    println!("server={}", server.id());
    std::process::exit(0);
}

/// Start this test binary as LocalBox and read its stdout line by line until
/// EOF or `limit`; return what was read and whether EOF arrived.
fn run_caller(test: &str, mode: &str, limit: Duration) -> (String, bool) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads", "1"])
        .env(ROLE, mode)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(Some(line)).is_err() {
                return;
            }
        }
        let _ = tx.send(None);
    });
    let _ = child.wait();
    let deadline = std::time::Instant::now() + limit;
    let mut text = String::new();
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(Some(line)) => {
                text.push_str(&line);
                text.push('\n');
            }
            Ok(None) => return (text, true),
            Err(_) => return (text, false),
        }
    }
}

/// End the stand-in server this test started, and only that process.
fn end_server(text: &str) {
    if let Some(pid) = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("server="))
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", pid.trim()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[test]
fn a_caller_reads_to_the_end_while_the_server_keeps_running() {
    match std::env::var(ROLE).as_deref() {
        Ok("clear") => act_as_localbox(true),
        Ok(_) => return,
        Err(_) => {}
    }
    let (text, ended) = run_caller(
        "a_caller_reads_to_the_end_while_the_server_keeps_running",
        "clear",
        Duration::from_secs(15),
    );
    end_server(&text);
    assert!(text.contains("server="), "{text:?}");
    assert!(
        ended,
        "the caller's read did not end while the server ran: {text:?}"
    );
    assert!(
        text.contains("inherited-ok"),
        "a child given Stdio::inherit lost the caller's stream: {text:?}"
    );
}

#[test]
fn without_clearing_the_server_holds_the_callers_pipe() {
    match std::env::var(ROLE).as_deref() {
        Ok("keep") => act_as_localbox(false),
        Ok(_) => return,
        Err(_) => {}
    }
    let (text, ended) = run_caller(
        "without_clearing_the_server_holds_the_callers_pipe",
        "keep",
        Duration::from_secs(3),
    );
    end_server(&text);
    assert!(text.contains("server="), "{text:?}");
    assert!(!ended, "this control should show the leak the fix removes");
}
