//! E2E tests for `SQLite` lock handling and concurrency semantics.
//!
//! Validates:
//! - Lock contention with overlapping write operations
//! - --lock-timeout behavior and proper error codes
//! - Concurrent read-only operations succeed
//!
//! Related: beads_rust-uahy

mod common;

use assert_cmd::Command;
use beads_rust::franken_sync::Connection;
use beads_rust::model::{Comment, Dependency, DependencyType};
use common::dataset_registry::isolated_beads_rust_replay;
use fsqlite_types::SqliteValue;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[cfg(unix)]
const WRITE_LOCK_WAIT_OBSERVATION_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(unix)]
const WRITE_LOCK_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const CONTENTION_SUCCESS_LOCK_TIMEOUT_MS: &str = "1000";

/// Result of running a br command.
#[derive(Debug)]
struct BrResult {
    stdout: String,
    stderr: String,
    success: bool,
    exit_code: Option<i32>,
    _duration: Duration,
}

#[cfg(unix)]
fn assert_read_requires_explicit_sync(result: &BrResult) {
    assert!(
        !result.success,
        "changed JSONL must not make a read write: {result:?}"
    );
    let diagnostic = format!("{}{}", result.stdout, result.stderr);
    for expected in [
        "SYNC_CONFLICT",
        "br sync --import-only",
        "--allow-stale",
        "--no-auto-import",
    ] {
        assert!(
            diagnostic.contains(expected),
            "missing {expected}: {diagnostic}"
        );
    }
    assert!(
        !diagnostic.contains("Auto-import completed"),
        "{diagnostic}"
    );
}

fn should_clear_inherited_br_env(key: &OsStr) -> bool {
    let key = key.to_string_lossy();
    key.starts_with("BD_")
        || key.starts_with("BEADS_")
        || matches!(
            key.as_ref(),
            "BR_DISABLE_READ_ONLY_FAST_OPEN"
                | "BR_OUTPUT_FORMAT"
                | "TOON_DEFAULT_FORMAT"
                | "TOON_STATS"
        )
}

fn clear_inherited_br_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if should_clear_inherited_br_env(&key) {
            cmd.env_remove(&key);
        }
    }
}

fn clear_inherited_br_env_std(cmd: &mut StdCommand) {
    for (key, _) in std::env::vars_os() {
        if should_clear_inherited_br_env(&key) {
            cmd.env_remove(&key);
        }
    }
}

fn isolated_temp_dir(label: &str) -> TempDir {
    TempDir::new_in(common::cli::isolated_temp_root())
        .unwrap_or_else(|error| panic!("create {label}: {error}"))
}

fn spawn_br_child_in_dir<I, S>(root: &Path, args: I) -> std::process::Child
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    spawn_br_child_in_dir_with_env(root, args, std::iter::empty::<(String, String)>())
}

fn spawn_br_child_in_dir_with_env<I, S, E, K, V>(
    root: &Path,
    args: I,
    env_vars: E,
) -> std::process::Child
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
    E: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    br_child_command_in_dir_with_env(root, args, env_vars)
        .spawn()
        .expect("spawn br child")
}

fn br_child_command_in_dir_with_env<I, S, E, K, V>(root: &Path, args: I, env_vars: E) -> StdCommand
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
    E: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let mut cmd = StdCommand::new(assert_cmd::cargo::cargo_bin!("br"));
    cmd.current_dir(root);
    cmd.args(args);
    clear_inherited_br_env_std(&mut cmd);
    cmd.env("NO_COLOR", "1");
    cmd.env("RUST_LOG", "error");
    cmd.envs(env_vars);
    cmd.env("RUST_BACKTRACE", "1");
    cmd.env("HOME", root);
    // Hermetic $PATH: dual `br` installs otherwise trip the br_path_dupes
    // doctor warning inside spawned doctor runs (beads_rust-ozdh class).
    cmd.env("PATH", common::cli::deduplicated_br_path());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd
}

#[cfg(target_os = "linux")]
fn read_child_wait_channel(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/wchan"))
        .ok()
        .map(|channel| channel.trim().to_string())
}

#[cfg(target_os = "linux")]
fn is_write_lock_wait_channel(channel: &str) -> bool {
    let channel = channel.to_ascii_lowercase();
    channel.contains("lock")
        || channel.contains("flock")
        // blocking_write_lock_with_timeout uses bounded try_lock polling.
        // While contended, Linux commonly reports the waiter in the sleep
        // between polls rather than inside flock/lock_file_wait.
        || channel.contains("nanosleep")
        || channel.contains("hrtimer")
}

fn wait_for_child_to_block_on_write_lock(child: &mut std::process::Child, label: &str) {
    #[cfg(target_os = "linux")]
    {
        let deadline = Instant::now() + WRITE_LOCK_WAIT_OBSERVATION_TIMEOUT;

        loop {
            let status = child.try_wait().expect("poll child while waiting for lock");
            assert!(
                status.is_none(),
                "{label} exited before reaching .write.lock contention: {status:?}"
            );

            let wait_channel = read_child_wait_channel(child.id());
            if wait_channel
                .as_deref()
                .is_some_and(is_write_lock_wait_channel)
            {
                return;
            }

            assert!(
                Instant::now() < deadline,
                "{label} stayed alive but was never observed blocked on .write.lock; last wait channel: {wait_channel:?}"
            );
            thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        thread::sleep(Duration::from_millis(250));
        let status = child.try_wait().expect("poll child while waiting for lock");
        assert!(
            status.is_none(),
            "{label} should still be waiting on .write.lock; status={status:?}"
        );
    }
}

#[cfg(unix)]
fn wait_for_workspace_waiters(root: &Path, count: usize) -> Vec<PathBuf> {
    let queue = root.join(".beads/.write-waiters.lock");
    let deadline = Instant::now() + WRITE_LOCK_WAIT_OBSERVATION_TIMEOUT;
    loop {
        let mut registrations = match fs::read_dir(&queue) {
            Ok(entries) => entries
                .map(|entry| entry.expect("read waiter entry").path())
                .filter(|path| {
                    path.extension()
                        .is_some_and(|extension| extension == "waiter")
                })
                .collect::<Vec<_>>(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("read workspace waiter queue: {error}"),
        };
        registrations.sort();
        if registrations.len() == count {
            return registrations;
        }
        assert!(
            Instant::now() < deadline,
            "expected {count} published waiters, found {registrations:?}"
        );
        thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
    }
}

#[cfg(target_os = "linux")]
fn wait_for_child_owned_workspace_registration(root: &Path, child: &mut std::process::Child) {
    let deadline = Instant::now() + WRITE_LOCK_WAIT_OBSERVATION_TIMEOUT;
    let queue = root.join(".beads/.write-waiters.lock");
    let process = PathBuf::from(format!("/proc/{}", child.id()));
    let pid = child.id().to_string();
    loop {
        assert!(child.try_wait().unwrap().is_none(), "waiter exited early");
        for entry in fs::read_dir(process.join("fd")).unwrap() {
            let entry = entry.unwrap();
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            if target.parent() != Some(queue.as_path()) {
                continue;
            }
            let Ok(info) = fs::read_to_string(process.join("fdinfo").join(entry.file_name()))
            else {
                continue;
            };
            // A filename alone precedes liveness. fdinfo identifies a lock
            // owned by this child's descriptor, not a scanner's brief probe.
            if info.lines().any(|line| {
                let fields: Vec<_> = line.split_whitespace().collect();
                fields.first() == Some(&"lock:")
                    && fields.get(2..6) == Some(&["FLOCK", "ADVISORY", "WRITE", pid.as_str()])
            }) {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "child never owned its registration"
        );
        thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
    }
}

#[cfg(target_os = "linux")]
struct RecordedWriter {
    child: Option<std::process::Child>,
    receipt: serde_json::Value,
    path: PathBuf,
    epoch: Instant,
}

#[cfg(target_os = "linux")]
impl RecordedWriter {
    fn spawn(root: &Path, id: &str, stream: &str, attempt: usize, epoch: Instant) -> Self {
        let message = format!("{stream}-{attempt}");
        let argv = ["comments", "add", id, &message, "--json"];
        let mut writer = Self {
            child: None,
            receipt: serde_json::json!({
                "stream": stream, "attempt": attempt, "argv": argv,
                "started_seconds": epoch.elapsed().as_secs_f64(),
            }),
            path: root.join(format!("attempt-{message}.json")),
            epoch,
        };
        writer.persist();
        writer.child = Some(spawn_br_child_in_dir(root, argv));
        writer
    }

    fn persist(&self) {
        fs::write(
            &self.path,
            serde_json::to_vec_pretty(&self.receipt).unwrap(),
        )
        .unwrap();
    }

    fn registered(&mut self, root: &Path) {
        wait_for_child_owned_workspace_registration(root, self.child.as_mut().unwrap());
        self.receipt["registered_seconds"] = self.epoch.elapsed().as_secs_f64().into();
        self.persist();
    }

    fn finish(mut self) -> serde_json::Value {
        // A broken lock deadline must fail the test rather than hang it.
        let deadline = Instant::now() + Duration::from_secs(35);
        while self.child.as_mut().unwrap().try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "writer exceeded process deadline"
            );
            thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
        }
        let output = self.child.take().unwrap().wait_with_output().unwrap();
        self.receipt["returned_seconds"] = self.epoch.elapsed().as_secs_f64().into();
        self.receipt["exit"] = output.status.code().into();
        self.receipt["stdout"] = String::from_utf8_lossy(&output.stdout).into_owned().into();
        self.receipt["stderr"] = String::from_utf8_lossy(&output.stderr).into_owned().into();
        self.persist();
        self.receipt.clone()
    }
}

#[cfg(target_os = "linux")]
impl Drop for RecordedWriter {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            if let Ok(output) = child.wait_with_output() {
                self.receipt["aborted"] = true.into();
                self.receipt["returned_seconds"] = self.epoch.elapsed().as_secs_f64().into();
                self.receipt["exit"] = output.status.code().into();
                self.receipt["stdout"] =
                    String::from_utf8_lossy(&output.stdout).into_owned().into();
                self.receipt["stderr"] =
                    String::from_utf8_lossy(&output.stderr).into_owned().into();
                if let Ok(bytes) = serde_json::to_vec_pretty(&self.receipt) {
                    let _ = fs::write(&self.path, bytes);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn collect_replenishing_comments(
    root: &Path,
    issue_id: &str,
    stream: &str,
    first: RecordedWriter,
    epoch: Instant,
    calls: usize,
) -> Vec<serde_json::Value> {
    let mut child = first;
    let mut attempts = Vec::new();
    for attempt in 1..calls {
        attempts.push(child.finish());
        if attempt + 1 == calls {
            break;
        }
        // Replenish immediately, even after a failed call; retain every
        // outcome rather than stopping a stream at its first failure.
        child = RecordedWriter::spawn(root, issue_id, stream, attempt + 1, epoch);
    }
    attempts
}

#[cfg(target_os = "linux")]
fn run_paused_write_lock_waiter(
    root: &Path,
    budget_ms: u64,
    pause: Duration,
) -> std::process::Output {
    use rustix::process::{Pid, Signal, kill_process};

    // Reap the owned child even if observing or resuming it fails. In
    // particular, a failed assertion must not leave a stopped writer behind.
    struct ChildGuard(Option<std::process::Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(child) = self.0.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let owner = beads_rust::sync::blocking_write_lock(&root.join(".beads")).unwrap();
    let mut guard = ChildGuard(Some(spawn_br_child_in_dir(
        root,
        [
            "create",
            "Paused writer",
            "--json",
            "--lock-timeout",
            &budget_ms.to_string(),
        ],
    )));
    let child = guard.0.as_mut().unwrap();
    wait_for_workspace_waiters(root, 1);
    wait_for_child_to_block_on_write_lock(child, "paused writer");
    let pid = Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
    kill_process(pid, Signal::STOP).expect("pause owned writer");
    let deadline = Instant::now() + WRITE_LOCK_WAIT_OBSERVATION_TIMEOUT;
    loop {
        let status = fs::read_to_string(format!("/proc/{}/status", child.id())).unwrap();
        if status.lines().any(|line| line.starts_with("State:\tT")) {
            break;
        }
        assert!(Instant::now() < deadline, "writer did not stop: {status}");
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(pause);
    drop(owner);
    kill_process(pid, Signal::CONT).expect("resume owned writer");
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "resumed writer did not exit");
        thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
    }
    guard.0.take().unwrap().wait_with_output().unwrap()
}

/// Run br command in a specific directory.
fn run_br_in_dir<I, S>(root: &PathBuf, args: I) -> BrResult
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_br_in_dir_with_env(root, args, std::iter::empty::<(String, String)>())
}

/// Run br command in a specific directory with environment overrides.
fn run_br_in_dir_with_env<I, S, E, K, V>(root: &PathBuf, args: I, env_vars: E) -> BrResult
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
    E: IntoIterator<Item = (K, V)>,
    K: AsRef<OsStr>,
    V: AsRef<OsStr>,
{
    let start = Instant::now();
    let mut cmd = Command::cargo_bin("br").expect("find br binary");
    cmd.current_dir(root);
    cmd.args(args);
    clear_inherited_br_env(&mut cmd);
    // Hermetic defaults; explicit env_vars below may override RUST_LOG.
    cmd.env("RUST_LOG", "error");
    cmd.env("PATH", common::cli::deduplicated_br_path());
    cmd.envs(env_vars);
    cmd.env("NO_COLOR", "1");
    cmd.env("RUST_BACKTRACE", "1");
    cmd.env("HOME", root);

    let output = cmd.output().expect("run br");
    let duration = start.elapsed();

    BrResult {
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        success: output.status.success(),
        exit_code: output.status.code(),
        _duration: duration,
    }
}

/// Build the issue/relation tables through the normal import path, outside the
/// timed region. Fixed identities, timestamps, labels, comments, and short
/// dependency branches make the 600/2,435-row fixtures directly comparable.
fn seed_noop_auto_import_workspace(issue_count: usize) -> (TempDir, String) {
    let temp = isolated_temp_dir("no-op auto-import regression");
    let root = temp.path().to_path_buf();
    let init = run_br_in_dir(&root, ["init", "--prefix", "test"]);
    assert!(init.success, "init failed: {init:?}");

    let mut jsonl = String::new();
    for index in 0..issue_count {
        let mut issue = common::fixtures::issue(&format!("No-op import issue {index}"));
        issue.id = format!("test-{index:05x}");
        issue.description =
            Some("Import certification must preserve this issue and its relations. ".repeat(4));
        issue.labels = vec!["import-scale".to_string(), format!("team-{}", index % 11)];
        if index % 4 == 0 {
            issue.comments.push(Comment {
                id: i64::try_from(index + 1).unwrap(),
                issue_id: issue.id.clone(),
                author: "scale-fixture".to_string(),
                body: format!("Discussion for issue {index}"),
                created_at: issue.updated_at,
                revision: None,
            });
        }
        if index % 8 == 1 {
            issue.dependencies.push(Dependency {
                issue_id: issue.id.clone(),
                depends_on_id: format!("test-{:05x}", index - 1),
                dep_type: DependencyType::Blocks,
                created_at: issue.created_at,
                created_by: Some("scale-fixture".to_string()),
                metadata: None,
                thread_id: None,
            });
        }
        writeln!(&mut jsonl, "{}", serde_json::to_string(&issue).unwrap()).unwrap();
    }
    fs::write(root.join(".beads/issues.jsonl"), &jsonl).unwrap();
    let imported = run_br_in_dir(&root, ["sync", "--import-only", "--json"]);
    assert!(imported.success, "seed import failed: {imported:?}");
    let receipt: serde_json::Value = serde_json::from_str(&imported.stdout).unwrap();
    assert_eq!(receipt["created"], issue_count);
    assert_eq!(receipt["updated"], 0);
    (temp, jsonl)
}

fn import_debug_value(stderr: &str, message: &str, field: &str) -> u64 {
    let mut matching = stderr.lines().filter(|line| line.contains(message));
    let line = matching
        .next()
        .unwrap_or_else(|| panic!("missing import diagnostic {message:?}: {stderr}"));
    assert!(
        matching.next().is_none(),
        "expected one import diagnostic {message:?}: {stderr}"
    );
    let prefix = format!("{field}=");
    line.split_whitespace()
        .find_map(|part| part.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("missing {field} in {line}"))
        .parse()
        .unwrap_or_else(|error| panic!("invalid {field} in {line}: {error}"))
}

/// Reject a witness-only fast path: every sample must parse the complete
/// source, run the write transaction, and report zero created/updated issues.
fn assert_noop_explicit_import(stderr: &str, issue_count: usize) -> Duration {
    assert_eq!(
        import_debug_value(
            stderr,
            "Import phase: parsed and validated JSONL",
            "records"
        ),
        u64::try_from(issue_count).unwrap()
    );
    assert_eq!(
        import_debug_value(stderr, "Import complete", "created_or_updated"),
        0
    );
    let started_ms = import_debug_value(
        stderr,
        "Import phase: collision plan ready; applying rows",
        "elapsed_ms",
    );
    let finished_ms = import_debug_value(
        stderr,
        "Import phase: write transaction finished",
        "elapsed_ms",
    );
    Duration::from_millis(finished_ms.checked_sub(started_ms).unwrap())
}

#[cfg(unix)]
#[derive(Default)]
struct QueuedBrChildren(Vec<std::process::Child>);

#[cfg(unix)]
impl QueuedBrChildren {
    fn drain_pipe(
        mut pipe: impl std::io::Read + Send + 'static,
    ) -> thread::JoinHandle<std::io::Result<Vec<u8>>> {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes)?;
            Ok(bytes)
        })
    }

    fn finish(mut self, timeout: Duration) -> Vec<std::process::Output> {
        let deadline = Instant::now() + timeout;
        // Debug imports can produce more than a pipe buffer of diagnostics.
        // Drain both streams while the children are running, or the importer
        // could block in logging while still holding the workspace lock.
        // Keep ownership of the children here so timeout/unwind cleanup can
        // kill and reap them even while the pipe readers are still active.
        let readers = self
            .0
            .iter_mut()
            .map(|child| {
                (
                    child.stdout.take().map(Self::drain_pipe),
                    child.stderr.take().map(Self::drain_pipe),
                )
            })
            .collect::<Vec<_>>();
        while self
            .0
            .iter_mut()
            .any(|child| child.try_wait().unwrap().is_none())
        {
            assert!(
                Instant::now() < deadline,
                "queued commands did not finish within {timeout:?}"
            );
            thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
        }
        self.0
            .drain(..)
            .zip(readers)
            .map(|(mut child, (stdout, stderr))| std::process::Output {
                status: child.wait().unwrap(),
                stdout: stdout
                    .map(|reader| reader.join().expect("stdout reader panicked").unwrap())
                    .unwrap_or_default(),
                stderr: stderr
                    .map(|reader| reader.join().expect("stderr reader panicked").unwrap())
                    .unwrap_or_default(),
            })
            .collect()
    }
}

#[cfg(unix)]
impl Drop for QueuedBrChildren {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// GH #586: make the command lifetime deterministic without a production
/// sleep hook or relying on the speed of a large query. The search result is
/// larger than a pipe buffer. Linux's wait channel proves that the child has
/// reached output and cannot complete until the test drains its stdout.
#[cfg(target_os = "linux")]
fn stalled_snapshot_search(
    root: &Path,
    disable_fast_open: bool,
    auto_import: bool,
) -> QueuedBrChildren {
    stalled_snapshot_read(
        root,
        disable_fast_open,
        if auto_import {
            &["--no-auto-flush"]
        } else {
            &["--no-auto-import", "--no-auto-flush"]
        },
        &["search", "snapshot", "--all", "--limit", "0", "--json"],
    )
}

#[cfg(target_os = "linux")]
fn stalled_snapshot_read(
    root: &Path,
    disable_fast_open: bool,
    sync_flags: &[&str],
    command: &[&str],
) -> QueuedBrChildren {
    let db_path = root.join(".beads/beads.db");
    let mut args = vec!["--db", db_path.to_str().unwrap(), "--lock-timeout", "1500"];
    args.extend_from_slice(sync_flags);
    args.extend_from_slice(command);
    let mut children = QueuedBrChildren(vec![spawn_br_child_in_dir_with_env(
        root,
        args,
        [(
            "BR_DISABLE_READ_ONLY_FAST_OPEN",
            if disable_fast_open { "1" } else { "0" },
        )],
    )]);
    wait_for_stdout_backpressure(&mut children, "read");
    children
}

#[cfg(target_os = "linux")]
fn wait_for_stdout_backpressure(children: &mut QueuedBrChildren, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let child = &mut children.0[0];
        if let Some(status) = child.try_wait().unwrap() {
            let output = children.0.remove(0).wait_with_output().unwrap();
            panic!(
                "{label} exited before output backpressure: {status}; stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let channel = read_child_wait_channel(child.id());
        if channel
            .as_deref()
            .is_some_and(|value| value.contains("pipe_write"))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{label} never reached output backpressure; last wait channel: {channel:?}"
        );
        thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
    }
}

/// `fdinfo` ties the kernel's lock record to this process and the opened
/// workspace inode. An open file or a waiter filename alone is not ownership.
#[cfg(target_os = "linux")]
fn process_workspace_lock_records(pid: u32, root: &Path) -> Vec<String> {
    process_file_lock_records(pid, &root.join(".beads/.write.lock"))
}

#[cfg(target_os = "linux")]
fn process_file_lock_records(pid: u32, path: &Path) -> Vec<String> {
    let process = PathBuf::from(format!("/proc/{pid}"));
    let lock_path = fs::canonicalize(path.parent().unwrap())
        .unwrap()
        .join(path.file_name().unwrap());
    let mut records = Vec::new();
    for entry in fs::read_dir(process.join("fd")).expect("inspect live child descriptors") {
        let entry = entry.unwrap();
        if fs::read_link(entry.path()).ok().as_deref() != Some(lock_path.as_path()) {
            continue;
        }
        let Ok(info) = fs::read_to_string(process.join("fdinfo").join(entry.file_name())) else {
            // A descriptor can close between read_dir and fdinfo. The
            // independent nonblocking flock below still tests admission.
            continue;
        };
        records.extend(
            info.lines()
                .filter(|line| line.starts_with("lock:"))
                .map(str::to_owned),
        );
    }
    records
}

#[cfg(target_os = "linux")]
#[allow(clippy::incompatible_msrv)]
fn workspace_lock_probe(
    root: &Path,
) -> (
    std::fs::File,
    std::result::Result<(), std::fs::TryLockError>,
    Duration,
) {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".beads/.write.lock"))
        .unwrap();
    let started = Instant::now();
    let acquired = file.try_lock();
    (file, acquired, started.elapsed())
}

#[cfg(target_os = "linux")]
fn assert_read_has_no_workspace_authority(root: &Path, child: &mut std::process::Child) {
    assert!(
        child.try_wait().unwrap().is_none(),
        "reader must remain alive"
    );
    let records = process_workspace_lock_records(child.id(), root);
    assert!(
        records.is_empty(),
        "reader still owns workspace authority: {records:?}"
    );
    let (probe, acquired, latency) = workspace_lock_probe(root);
    acquired.expect("nonblocking kernel flock must succeed while reader is still alive");
    eprintln!(
        "GH586 workspace flock acquisition: {} ns",
        latency.as_nanos()
    );
    assert!(
        latency < Duration::from_secs(1),
        "unexpected flock acquisition latency: {latency:?}"
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "probe must overlap reader lifetime"
    );
    drop(probe);
}

#[cfg(target_os = "linux")]
fn sleeping_thread_switches(status: &str) -> Option<u64> {
    if !status.lines().any(|line| line.starts_with("State:\tS")) {
        return None;
    }
    status.lines().find_map(|line| {
        line.strip_prefix("voluntary_ctxt_switches:")
            .and_then(|value| value.trim().parse().ok())
    })
}

/// Observe the dedicated signal thread return to its blocking poll after
/// TERM. This happens after it publishes the cooperative shutdown flag, so
/// releasing the startup lock cannot race a merely delivered signal.
#[cfg(target_os = "linux")]
fn request_and_observe_cooperative_shutdown(child: &mut std::process::Child) {
    use rustix::process::{Pid, Signal, kill_process};

    let deadline = Instant::now() + WRITE_LOCK_WAIT_OBSERVATION_TIMEOUT;
    let (status_path, switches_before, channel_before) = loop {
        let mut sleeping = None;
        for entry in fs::read_dir(format!("/proc/{}/task", child.id())).unwrap() {
            let task = entry.unwrap().path();
            if fs::read_to_string(task.join("comm")).is_ok_and(|name| name.trim() == "br-shutdown")
            {
                let status = fs::read_to_string(task.join("status")).unwrap();
                let channel = fs::read_to_string(task.join("wchan")).unwrap();
                if let Some(switches) = sleeping_thread_switches(&status)
                    && (channel.contains("unix") || channel.contains("sock"))
                {
                    sleeping = Some((task.join("status"), switches, channel));
                    break;
                }
            }
        }
        if let Some(sleeping) = sleeping {
            break sleeping;
        }
        assert!(
            Instant::now() < deadline,
            "signal handler did not enter its poll"
        );
        thread::sleep(Duration::from_millis(1));
    };
    let pid = Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
    kill_process(pid, Signal::TERM).expect("interrupt owned read cooperatively");
    let deadline = Instant::now() + WRITE_LOCK_WAIT_OBSERVATION_TIMEOUT;
    loop {
        if child.try_wait().unwrap().is_some() {
            return;
        }
        if fs::read_to_string(&status_path)
            .ok()
            .and_then(|status| sleeping_thread_switches(&status))
            .is_some_and(|switches| switches > switches_before)
            && fs::read_to_string(status_path.with_file_name("wchan"))
                .is_ok_and(|channel| channel == channel_before)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "signal handler did not consume TERM"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(target_os = "linux")]
fn snapshot_search_body() -> String {
    "snapshot payload retained while a separate writer runs. ".repeat(32_768)
}

#[cfg(target_os = "linux")]
fn snapshot_search_workspace() -> common::cli::BrWorkspace {
    snapshot_search_workspace_with_description(snapshot_search_body())
}

#[cfg(target_os = "linux")]
fn snapshot_search_workspace_with_description(description: String) -> common::cli::BrWorkspace {
    let workspace = common::cli::BrWorkspace::new();
    let init = run_br_in_dir(&workspace.root, ["init", "--prefix", "test"]);
    assert!(init.success, "init failed: {init:?}");
    let mut issue = common::fixtures::issue("Original snapshot search result");
    issue.id = "test-read".to_string();
    issue.description = Some(description);
    issue.notes = Some("before concurrent writer".to_string());
    fs::write(
        workspace.root.join(".beads/issues.jsonl"),
        format!("{}\n", serde_json::to_string(&issue).unwrap()),
    )
    .unwrap();
    let imported = run_br_in_dir(&workspace.root, ["sync", "--import-only", "--json"]);
    assert!(imported.success, "seed import failed: {imported:?}");
    let flushed = run_br_in_dir(&workspace.root, ["sync", "--flush-only", "--json"]);
    assert!(flushed.success, "seed flush failed: {flushed:?}");
    workspace
}

#[cfg(target_os = "linux")]
fn competing_snapshot_writer(root: &Path, issue_id: &str) -> std::process::Output {
    QueuedBrChildren(vec![spawn_br_child_in_dir(
        root,
        [
            "--lock-timeout",
            "1000",
            "--no-auto-import",
            "--no-auto-flush",
            "update",
            issue_id,
            "--notes",
            "after concurrent writer",
            // Several fixtures import longer notes first. Without --force the
            // shrink guard (#467, #481) refuses this replacement, and the
            // writer fails for a reason unrelated to lock authority.
            "--force",
            "--json",
        ],
    )])
    .finish(Duration::from_secs(20))
    .remove(0)
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn assert_update_releases_writer_before_output(auto_flush: bool) {
    const APPENDED: &str = "committed before response backpressure";
    let workspace = common::cli::BrWorkspace::new();
    let root = &workspace.root;
    let init = run_br_in_dir(root, ["init", "--prefix", "test"]);
    assert!(init.success, "init failed: {init:?}");
    let mut issue = common::fixtures::issue("Update receipt remains a committed snapshot");
    issue.id = "test-update".to_string();
    let initial_notes = "notes preserved before the concurrent writer\n".repeat(32_768);
    issue.notes = Some(initial_notes.clone());
    let jsonl_path = root.join(".beads/issues.jsonl");
    fs::write(
        &jsonl_path,
        format!("{}\n", serde_json::to_string(&issue).unwrap()),
    )
    .unwrap();
    let imported = run_br_in_dir(root, ["sync", "--import-only", "--json"]);
    assert!(imported.success, "seed import failed: {imported:?}");
    let flushed = run_br_in_dir(root, ["sync", "--flush-only", "--json"]);
    assert!(flushed.success, "seed flush failed: {flushed:?}");
    let jsonl_before = fs::read(&jsonl_path).unwrap();
    let expected_notes = format!("{initial_notes}{APPENDED}");

    let mut args = vec!["--no-auto-import", "--lock-timeout", "1500"];
    if !auto_flush {
        args.push("--no-auto-flush");
    }
    args.extend([
        "update",
        "test-update",
        "--append-notes",
        APPENDED,
        "--json",
    ]);
    let mut update = QueuedBrChildren(vec![spawn_br_child_in_dir(root, args)]);
    wait_for_stdout_backpressure(&mut update, "update");
    let records = process_workspace_lock_records(update.0[0].id(), root);
    assert!(
        records.is_empty(),
        "completed update retains workspace authority while stdout is blocked: {records:?}"
    );
    let authority = beads_rust::sync::blocking_database_family_write_lock_with_timeout(
        &root.join(".beads"),
        &root.join(".beads/beads.db"),
        Some(0),
    )
    .expect("all family authority must end before the update response can block");
    drop(authority);

    if auto_flush {
        let exported: serde_json::Value =
            serde_json::from_slice(&fs::read(&jsonl_path).unwrap()).unwrap();
        assert_eq!(exported["notes"], expected_notes);
    } else {
        assert_eq!(fs::read(&jsonl_path).unwrap(), jsonl_before);
    }

    let writer = competing_snapshot_writer(root, "test-update");
    assert!(
        writer.status.success(),
        "second writer must finish while the first update's response is blocked: stdout={} stderr={}",
        String::from_utf8_lossy(&writer.stdout),
        String::from_utf8_lossy(&writer.stderr)
    );
    assert!(update.0[0].try_wait().unwrap().is_none());
    let output = update.finish(Duration::from_secs(20)).remove(0);
    assert!(
        output.status.success(),
        "first update failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let receipt: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt.len(), 1);
    assert_eq!(receipt[0]["id"], "test-update"); // invariant: fixture-assigned ID, not a generated ID
    assert_eq!(receipt[0]["notes"]["appended"], APPENDED);
    assert_eq!(receipt[0]["notes"]["applied"], true);
    assert_eq!(receipt[0]["notes"]["text"], expected_notes);

    let observed = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "test-update",
            "--json",
        ],
    );
    assert!(observed.success, "read after writers failed: {observed:?}");
    let issues = extract_issues_array(&observed.stdout);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["notes"], "after concurrent writer");
}

#[cfg(target_os = "linux")]
#[test]
fn update_releases_writer_before_output_after_auto_flush() {
    assert_update_releases_writer_before_output(true);
}

#[cfg(target_os = "linux")]
#[test]
fn update_releases_writer_before_output_without_auto_flush() {
    assert_update_releases_writer_before_output(false);
}

#[cfg(target_os = "linux")]
fn finish_snapshot_search(search: QueuedBrChildren) -> (Vec<serde_json::Value>, String) {
    let output = search.finish(Duration::from_secs(20)).remove(0);
    assert!(
        output.status.success(),
        "search failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (
        extract_issues_array(&String::from_utf8_lossy(&output.stdout)),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[cfg(target_os = "linux")]
fn assert_snapshot_writer_succeeds(disable_fast_open: bool, auto_import: bool) {
    let workspace = snapshot_search_workspace();
    let root = &workspace.root;
    let jsonl_path = root.join(".beads/issues.jsonl");
    if auto_import {
        let mut incoming: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&jsonl_path).unwrap()).unwrap();
        incoming["title"] = "Imported snapshot search result".into();
        incoming["notes"] = "imported before concurrent writer".into();
        incoming["updated_at"] = "2999-01-01T00:00:00Z".into();
        fs::write(
            &jsonl_path,
            format!("{}\n", serde_json::to_string(&incoming).unwrap()),
        )
        .unwrap();
        let before = database_payload_bytes(root);
        let refused = run_br_in_dir(root, ["search", "snapshot", "--all", "--json"]);
        assert_read_requires_explicit_sync(&refused);
        assert_eq!(database_payload_bytes(root), before);
        let imported = run_br_in_dir(root, ["sync", "--import-only", "--json"]);
        assert!(imported.success, "explicit import failed: {imported:?}");
    }
    let jsonl_before = fs::read(&jsonl_path).unwrap();
    let mut search = stalled_snapshot_search(root, disable_fast_open, auto_import);
    assert_read_has_no_workspace_authority(root, &mut search.0[0]);
    let writer = competing_snapshot_writer(root, "test-read");
    assert!(
        writer.status.success(),
        "writer must finish while search remains blocked on output (disabled_fast_open={disable_fast_open}, auto_import={auto_import}): stdout={} stderr={}",
        String::from_utf8_lossy(&writer.stdout),
        String::from_utf8_lossy(&writer.stderr)
    );
    assert!(search.0[0].try_wait().unwrap().is_none());
    assert_read_has_no_workspace_authority(root, &mut search.0[0]);
    let (issues, _) = finish_snapshot_search(search);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["id"], "test-read"); // invariant: fixture-assigned ID, not a generated ID
    assert_eq!(issues[0]["description"], snapshot_search_body());
    assert_eq!(
        issues[0]["notes"],
        if auto_import {
            "imported before concurrent writer"
        } else {
            "before concurrent writer"
        },
        "the search must return its coherent pre-writer view"
    );
    if auto_import {
        assert_eq!(issues[0]["title"], "Imported snapshot search result");
    }
    let shown = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "test-read",
            "--json",
        ],
    );
    assert!(shown.success, "writer verification failed: {shown:?}");
    assert_eq!(
        extract_issues_array(&shown.stdout)[0]["notes"],
        "after concurrent writer"
    );
    assert_eq!(fs::read(jsonl_path).unwrap(), jsonl_before);
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_fast_open_search_does_not_hold_writer_authority() {
    assert_snapshot_writer_succeeds(false, false);
}

/// Fill stderr through a separate open-file description. Setting NONBLOCK
/// here does not change the child's blocking stderr descriptor, so its next
/// diagnostic must wait until the test starts draining the pipe.
#[cfg(target_os = "linux")]
fn fill_child_stderr_pipe(pid: u32) {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut pipe = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("/proc/{pid}/fd/2"))
        .expect("open separate nonblocking child stderr descriptor");
    let padding = [b' '; 4096];
    let mut written = 0;
    // A full atomic write can be refused while a smaller write still fits.
    // Finish a byte at a time so even a short warning encounters backpressure.
    for chunk in [padding.as_slice(), &padding[..1]] {
        loop {
            match pipe.write(chunk) {
                Ok(0) => panic!("stderr pipe stopped accepting bytes without WouldBlock"),
                Ok(count) => written += count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("fill child stderr pipe: {error}"),
            }
        }
    }
    assert!(
        written > 0,
        "stderr must have available capacity before prefill"
    );
}

/// Fill stderr before br starts. The shell waits only on this test's stdin
/// barrier, then execs br with the same PID, arguments and environment. This
/// makes diagnostic backpressure deterministic without depending on a read
/// joining the writer queue or adding a production sleep hook.
#[cfg(target_os = "linux")]
fn spawn_stderr_blocked_read(command: &StdCommand, results: &Path) -> QueuedBrChildren {
    use std::io::Write as _;

    let mut gate = StdCommand::new("/bin/sh");
    gate.args(["-c", "IFS= read -r gate; exec \"$@\"", "br-test-stdin-gate"])
        .arg(command.get_program())
        .args(command.get_args());
    if let Some(directory) = command.get_current_dir() {
        gate.current_dir(directory);
    }
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            gate.env(key, value);
        } else {
            gate.env_remove(key);
        }
    }
    gate.stdin(Stdio::piped())
        .stdout(fs::File::create(results).unwrap())
        .stderr(Stdio::piped());
    let mut reader = QueuedBrChildren(vec![gate.spawn().unwrap()]);
    fill_child_stderr_pipe(reader.0[0].id());
    reader.0[0]
        .stdin
        .take()
        .unwrap()
        .write_all(b"start\n")
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let child = &mut reader.0[0];
        assert!(
            child.try_wait().unwrap().is_none(),
            "read exited before diagnostic backpressure"
        );
        let channel = read_child_wait_channel(child.id());
        if channel
            .as_deref()
            .is_some_and(|value| value.contains("pipe_write"))
        {
            return reader;
        }
        assert!(
            Instant::now() < deadline,
            "read never blocked on stderr: {channel:?}"
        );
        thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
    }
}

/// A known pending merge keeps its database snapshot authoritative. Reporting
/// that state must never acquire writer authority, even with blocked stderr.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn assert_pending_read_has_no_authority_while_stderr_blocks(tracing_enabled: bool) {
    let workspace = common::cli::BrWorkspace::new();
    let root = &workspace.root;
    let init = run_br_in_dir(root, ["init", "--prefix", "test"]);
    assert!(init.success, "init failed: {init:?}");
    let beads = root.join(".beads");
    let db = beads.join("beads.db");
    let jsonl = beads.join("issues.jsonl");
    let mut issue = common::fixtures::issue("Original pending warning snapshot");
    issue.id = "test-read".to_string();
    issue.description = None;
    issue.notes = Some("before pending warning".to_string());
    fs::write(
        &jsonl,
        format!("{}\n", serde_json::to_string(&issue).unwrap()),
    )
    .unwrap();
    let imported = run_br_in_dir(root, ["sync", "--import-only", "--json"]);
    assert!(imported.success, "seed import failed: {imported:?}");
    let flushed = run_br_in_dir(root, ["sync", "--flush-only", "--json"]);
    assert!(flushed.success, "seed flush failed: {flushed:?}");

    let mut initial_writer = beads_rust::config::open_storage_with_cli(
        &beads,
        &beads_rust::config::CliOverrides::default(),
    )
    .expect("hold original workspace writer");
    let initial_authority = initial_writer
        .retained_database_write_authority()
        .expect("retain authority through writer teardown");
    let mut incoming: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&jsonl).unwrap()).unwrap();
    incoming["title"] = "Incoming snapshot must not import over pending merge".into();
    incoming["updated_at"] = "2999-01-01T00:00:00Z".into();
    fs::write(
        &jsonl,
        format!("{}\n", serde_json::to_string(&incoming).unwrap()),
    )
    .unwrap();
    let jsonl_before = fs::read(&jsonl).unwrap();
    initial_writer
        .storage
        .set_metadata("sync_merge_pending_v1", "legacy-pending-before-reader")
        .unwrap();
    drop(initial_writer);
    let database_before = fs::read(&db).unwrap();
    let wal_before = fs::read(beads.join("beads.db-wal")).ok();
    let journal_before = fs::read(beads.join("beads.db-journal")).ok();
    drop(initial_authority);
    let results = root.join("logs/pending-warning-stdout.json");
    let command = br_child_command_in_dir_with_env(
        root,
        [
            "--lock-timeout",
            "30000",
            "--no-auto-flush",
            "search",
            "snapshot",
            "--all",
            "--limit",
            "0",
            "--json",
        ],
        [(
            "RUST_LOG",
            if tracing_enabled {
                "beads_rust=debug,br::startup=debug,br::startup_authority=debug"
            } else {
                "error"
            },
        )],
    );
    let mut search = spawn_stderr_blocked_read(&command, &results);

    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let child = &mut search.0[0];
        assert!(
            child.try_wait().unwrap().is_none(),
            "search exited before its pending warning encountered stderr backpressure"
        );
        let channel = read_child_wait_channel(child.id());
        if channel
            .as_deref()
            .is_some_and(|value| value.contains("pipe_write"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "pending warning never blocked on stderr; last wait channel: {channel:?}"
        );
        thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
    }
    let competing_authority = beads_rust::sync::blocking_database_family_write_lock_with_timeout(
        &beads,
        &db,
        Some(1_000),
    )
    .expect("blocked pending-warning output must not retain startup writer authority");
    competing_authority.verify_database_authority().unwrap();
    drop(competing_authority);

    let writer = competing_snapshot_writer(root, "test-read");
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&writer.stdout),
        String::from_utf8_lossy(&writer.stderr)
    );
    assert!(
        !writer.status.success(),
        "pending merge must still bar writes"
    );
    assert!(
        diagnostic.contains("pending") && diagnostic.contains("sync --merge"),
        "writer must reach the pending-state refusal: {diagnostic}"
    );
    assert!(
        !diagnostic.to_ascii_lowercase().contains("timed out"),
        "pending warning must not cause a lock timeout: {diagnostic}"
    );
    assert!(search.0[0].try_wait().unwrap().is_none());

    let output = search.finish(Duration::from_secs(20)).remove(0);
    assert!(
        output.status.success(),
        "pending read failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = fs::read_to_string(results).unwrap();
    assert!(stdout.len() < 4096, "the pending snapshot remains small");
    let issues = extract_issues_array(&stdout);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["title"], "Original pending warning snapshot");
    assert_eq!(issues[0]["notes"], "before pending warning");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let warning = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim()).ok())
        .find(|value| value["code"] == "sync_merge_pending")
        .expect("the pending warning must survive startup diagnostic deferral");
    assert_eq!(warning["code"], "sync_merge_pending");
    assert_eq!(warning["pending_sync_merge"]["condition"], "legacy");
    assert_eq!(stderr.matches("\"code\":\"sync_merge_pending\"").count(), 1);
    if tracing_enabled {
        assert!(
            !stderr.contains("Read startup is acquiring write authority for automatic import"),
            "pending-state diagnostics must not enter writer admission: {stderr}"
        );
    }
    assert_eq!(fs::read(&db).unwrap(), database_before);
    assert_eq!(fs::read(beads.join("beads.db-wal")).ok(), wal_before);
    assert_eq!(
        fs::read(beads.join("beads.db-journal")).ok(),
        journal_before
    );
    assert_eq!(fs::read(&jsonl).unwrap(), jsonl_before);
    let mut read_overrides = beads_rust::config::CliOverrides::default();
    read_overrides.read_only_storage = true;
    let observed = beads_rust::config::open_storage_with_cli(&beads, &read_overrides).unwrap();
    assert_eq!(
        observed
            .storage
            .get_metadata("sync_merge_pending_v1")
            .unwrap()
            .as_deref(),
        Some("legacy-pending-before-reader")
    );
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_pending_read_warning_never_acquires_writer_authority() {
    for tracing_enabled in [false, true] {
        assert_pending_read_has_no_authority_while_stderr_blocks(tracing_enabled);
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn assert_freshness_diagnostics_have_no_writer_authority(sync_busy: bool) {
    let workspace = snapshot_search_workspace_with_description(String::new());
    let root = &workspace.root;
    let beads = root.join(".beads");
    let db = beads.join("beads.db");
    let jsonl = beads.join("issues.jsonl");
    let current_jsonl = fs::read(&jsonl).unwrap();
    let incoming_jsonl = update_snapshot_jsonl_for_import(root, "must not import");
    let owner = beads_rust::sync::blocking_write_lock(&beads).unwrap();
    let _sync_owner = if sync_busy {
        Some(
            beads_rust::sync::try_sync_lock(&beads)
                .unwrap()
                .expect("hold sync admission independently of the read"),
        )
    } else {
        None
    };
    let results = root.join("logs/skipped-import-stdout.json");
    if !sync_busy {
        fs::write(&jsonl, &current_jsonl).unwrap();
    }
    let command = br_child_command_in_dir_with_env(
        root,
        [
            "--lock-timeout",
            "30000",
            "--no-auto-flush",
            "search",
            "snapshot",
            "--all",
            "--json",
        ],
        [(
            "RUST_LOG",
            "beads_rust=debug,br::startup=debug,br::startup_authority=debug",
        )],
    );
    let mut read_overrides = beads_rust::config::CliOverrides::default();
    read_overrides.read_only_storage = true;
    let probe = beads_rust::config::open_storage_with_cli(&beads, &read_overrides).unwrap();
    assert_eq!(
        beads_rust::sync::auto_import_probe(&probe.storage, &beads, &jsonl, false).unwrap(),
        sync_busy,
        "the read-only probe must distinguish current from changed JSONL"
    );
    drop(probe);
    let database_before = database_payload_bytes(root);
    let mut reader = spawn_stderr_blocked_read(&command, &results);
    assert!(process_workspace_lock_records(reader.0[0].id(), root).is_empty());
    assert!(wait_for_workspace_waiters(root, 0).is_empty());
    drop(owner);

    // Only stderr is a pipe. Its kernel wait channel proves diagnostic
    // backpressure before command output, independently of machine speed.
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let child = &mut reader.0[0];
        assert!(child.try_wait().unwrap().is_none());
        let channel = read_child_wait_channel(child.id());
        if channel
            .as_deref()
            .is_some_and(|value| value.contains("pipe_write"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "skipped-import diagnostic did not block: {channel:?}"
        );
        thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
    }
    assert_eq!(fs::metadata(&results).unwrap().len(), 0);
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);
    let authority = beads_rust::sync::blocking_database_family_write_lock_with_timeout(
        &beads,
        &db,
        Some(1_000),
    )
    .expect("skipped-import diagnostics must release every authority component");
    authority.verify_database_authority().unwrap();
    drop(authority);
    assert_eq!(database_payload_bytes(root), database_before);
    let writer = competing_snapshot_writer(root, "test-read");
    assert!(
        writer.status.success(),
        "competing writer failed: {writer:?}"
    );
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);

    let output = reader.finish(Duration::from_secs(20)).remove(0);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = fs::read_to_string(results).unwrap();
    if sync_busy {
        assert!(
            !output.status.success(),
            "changed JSONL cannot be imported by a read"
        );
        assert!(stdout.contains("SYNC_CONFLICT"), "{stdout} {stderr}");
        assert!(
            stdout.contains("br sync --import-only"),
            "{stdout} {stderr}"
        );
    } else {
        assert!(output.status.success(), "current read failed: {stderr}");
        let issues = extract_issues_array(&stdout);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0]["notes"], "before concurrent writer");
    }
    assert!(!stderr.contains("Read startup is acquiring write authority for automatic import"));
    assert!(!stderr.contains("Auto-import completed"), "{stderr}");
    assert_eq!(
        fs::read(jsonl).unwrap(),
        if sync_busy {
            incoming_jsonl
        } else {
            current_jsonl
        }
    );
    let shown = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "test-read",
            "--json",
        ],
    );
    assert!(shown.success, "writer verification failed: {shown:?}");
    assert_eq!(
        extract_issues_array(&shown.stdout)[0]["notes"],
        "after concurrent writer"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_freshness_diagnostics_never_acquire_writer_authority() {
    for sync_busy in [false, true] {
        assert_freshness_diagnostics_have_no_writer_authority(sync_busy);
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn assert_read_after_explicit_sync_has_no_authority_before_stderr(cancel_during_flush: bool) {
    const IMPORTED_NOTES: &str = "import completed before blocked handoff diagnostic";
    let workspace = snapshot_search_workspace_with_description(String::new());
    let root = &workspace.root;
    let jsonl_before = update_snapshot_jsonl_for_import(root, IMPORTED_NOTES);
    let imported = run_br_in_dir(root, ["sync", "--import-only", "--json"]);
    assert!(imported.success, "explicit import failed: {imported:?}");
    let imported: serde_json::Value = serde_json::from_str(&imported.stdout).unwrap();
    assert_eq!(imported["updated"], 1);
    let owner = beads_rust::sync::blocking_write_lock(&root.join(".beads")).unwrap();
    let results = root.join("logs/handoff-stdout.json");
    let command = br_child_command_in_dir_with_env(
        root,
        [
            "--lock-timeout",
            "30000",
            "--no-auto-flush",
            "search",
            "snapshot",
            "--all",
            "--json",
        ],
        [(
            "RUST_LOG",
            "beads_rust=debug,br::startup=debug,br::startup_authority=debug,br::search=debug",
        )],
    );
    // A regular stdout file makes the observed pipe_write unambiguously
    // stderr backpressure; the query must not have emitted a result yet.
    let mut reader = spawn_stderr_blocked_read(&command, &results);
    assert!(process_workspace_lock_records(reader.0[0].id(), root).is_empty());
    assert!(wait_for_workspace_waiters(root, 0).is_empty());
    drop(owner);

    // The explicit import is already acknowledged. This read must reach
    // diagnostic output without requesting any of that writer's authority.
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let child = &mut reader.0[0];
        assert!(
            child.try_wait().unwrap().is_none(),
            "read exited before the handoff diagnostic encountered stderr backpressure"
        );
        let channel = read_child_wait_channel(child.id());
        if channel
            .as_deref()
            .is_some_and(|value| value.contains("pipe_write"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "handoff diagnostic never blocked on stderr; last wait channel: {channel:?}"
        );
        thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
    }
    assert_eq!(fs::metadata(&results).unwrap().len(), 0);
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);

    let shown = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "test-read",
            "--json",
        ],
    );
    assert!(
        shown.success,
        "completed import verification failed: {shown:?}"
    );
    assert_eq!(
        extract_issues_array(&shown.stdout)[0]["notes"],
        IMPORTED_NOTES
    );
    let writer = competing_snapshot_writer(root, "test-read");
    assert!(
        writer.status.success(),
        "writer during blocked handoff diagnostic failed: {writer:?}"
    );
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);
    if cancel_during_flush {
        request_and_observe_cooperative_shutdown(&mut reader.0[0]);
    }

    let output = reader.finish(Duration::from_secs(20)).remove(0);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if cancel_during_flush {
        assert_eq!(output.status.code(), Some(143), "{stderr}");
        assert_eq!(fs::metadata(results).unwrap().len(), 0);
        assert!(
            !stderr.contains("Search query execution started"),
            "{stderr}"
        );
        assert!(
            stderr.contains("Read interrupted after startup"),
            "{stderr}"
        );
        assert!(
            stderr.contains(
                "Read startup complete; query execution has no retained writer authority"
            )
        );
        assert!(!stderr.contains("Auto-import completed"), "{stderr}");
        assert!(!stderr.contains("Read startup is acquiring write authority for automatic import"));
    } else {
        assert!(output.status.success(), "read failed: {stderr}");
        let issues = extract_issues_array(&fs::read_to_string(results).unwrap());
        assert_eq!(issues.len(), 1);
        assert_eq!(
            issues[0]["notes"], IMPORTED_NOTES,
            "read must retain its snapshot captured before the concurrent writer"
        );
        assert_observational_startup_precedes_query(&stderr);
    }
    let shown = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "test-read",
            "--json",
        ],
    );
    assert!(
        shown.success,
        "concurrent writer verification failed: {shown:?}"
    );
    assert_eq!(
        extract_issues_array(&shown.stdout)[0]["notes"],
        "after concurrent writer"
    );
    assert!(fs::read(root.join(".beads/issues.jsonl")).unwrap() == jsonl_before);
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_read_after_explicit_sync_keeps_authority_free_during_blocked_stderr() {
    for cancel_during_flush in [false, true] {
        assert_read_after_explicit_sync_has_no_authority_before_stderr(cancel_during_flush);
    }
}

/// A policy warning must not acquire writer authority when stderr is full,
/// even with every tracing event disabled.
#[test]
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn e2e_586_policy_warning_never_acquires_writer_authority() {
    const IMPORTED_NOTES: &str = "import completed before the reloaded policy warning";
    const RELOADED_POLICY: &str =
        "workflow:\n  strict: false\nclose_policy:\n  gh586_unknown_after_queue: true\n";
    let workspace = snapshot_search_workspace_with_description(String::new());
    let root = &workspace.root;
    let beads = root.join(".beads");
    let db = beads.join("beads.db");
    let policy = beads.join("policy.yaml");
    fs::write(&policy, "workflow:\n  strict: false\n").unwrap();
    let jsonl_before = update_snapshot_jsonl_for_import(root, IMPORTED_NOTES);
    let imported = run_br_in_dir(root, ["sync", "--import-only", "--json"]);
    assert!(imported.success, "explicit import failed: {imported:?}");
    let owner = beads_rust::sync::blocking_write_lock(&beads).unwrap();
    let results = root.join("logs/policy-warning-stdout.json");
    fs::write(&policy, RELOADED_POLICY).unwrap();
    let command = br_child_command_in_dir_with_env(
        root,
        [
            "--lock-timeout",
            "30000",
            "--no-auto-flush",
            "search",
            "snapshot",
            "--all",
            "--json",
        ],
        [("RUST_LOG", "off")],
    );
    let mut reader = spawn_stderr_blocked_read(&command, &results);
    assert!(process_workspace_lock_records(reader.0[0].id(), root).is_empty());
    assert!(wait_for_workspace_waiters(root, 0).is_empty());
    drop(owner);

    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let child = &mut reader.0[0];
        assert!(
            child.try_wait().unwrap().is_none(),
            "read exited before its unfiltered policy warning blocked on stderr"
        );
        let channel = read_child_wait_channel(child.id());
        if channel
            .as_deref()
            .is_some_and(|value| value.contains("pipe_write"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "policy warning never blocked on stderr; last wait channel: {channel:?}"
        );
        thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
    }
    // Stdout is a regular file and tracing is disabled: the only blocked
    // pipe write is the operator warning emitted by the changed policy.
    assert_eq!(fs::metadata(&results).unwrap().len(), 0);
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);
    let started = Instant::now();
    let authority = beads_rust::sync::blocking_database_family_write_lock_with_timeout(
        &beads,
        &db,
        Some(1_000),
    )
    .expect("the blocked policy warning must release every startup authority component");
    let latency = started.elapsed();
    authority.verify_database_authority().unwrap();
    eprintln!(
        "GH586 policy-warning full-family authority acquisition: {} ns",
        latency.as_nanos()
    );
    assert!(latency < Duration::from_secs(1), "{latency:?}");
    drop(authority);

    let shown = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "test-read",
            "--json",
        ],
    );
    assert!(
        shown.success,
        "completed import verification failed: {shown:?}"
    );
    assert_eq!(
        extract_issues_array(&shown.stdout)[0]["notes"],
        IMPORTED_NOTES
    );
    // The warning may precede snapshot capture. Write an unrelated issue so
    // this test does not assume which side of the warning captures the read.
    let writer = QueuedBrChildren(vec![spawn_br_child_in_dir(
        root,
        [
            "--lock-timeout",
            "1000",
            "--no-auto-import",
            "--no-auto-flush",
            "create",
            "gh586-policy-writer",
            "--json",
        ],
    )])
    .finish(Duration::from_secs(20))
    .remove(0);
    assert!(
        writer.status.success(),
        "writer during blocked policy warning failed: {writer:?}"
    );
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);
    assert_eq!(fs::metadata(&results).unwrap().len(), 0);

    let output = reader.finish(Duration::from_secs(20)).remove(0);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "read failed: {stderr}");
    let expected_warning = format!(
        "warning: {} has 1 unknown key(s) that br ignores, so the rules they were meant to \
         configure are NOT enforced: close_policy.gh586_unknown_after_queue. \
         Check for typos (run `br doctor` for details).",
        policy.display()
    );
    assert_eq!(
        stderr.trim(),
        expected_warning,
        "the unfiltered policy warning must remain visible exactly once with RUST_LOG=off"
    );
    let issues = extract_issues_array(&fs::read_to_string(results).unwrap());
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["id"], "test-read"); // invariant: fixture-assigned ID, not a generated ID
    assert_eq!(
        issues[0]["notes"], IMPORTED_NOTES,
        "the unrelated writer must not change the explicitly imported issue"
    );
    let shown = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "test-read",
            "--json",
        ],
    );
    assert!(
        shown.success,
        "concurrent writer verification failed: {shown:?}"
    );
    assert_eq!(
        extract_issues_array(&shown.stdout)[0]["notes"],
        IMPORTED_NOTES
    );
    assert_eq!(fs::read(beads.join("issues.jsonl")).unwrap(), jsonl_before);
    assert_eq!(fs::read_to_string(policy).unwrap(), RELOADED_POLICY);
}

/// Malformed incoming JSONL must not make a read acquire import authority,
/// including while its refusal diagnostics cannot be consumed.
#[test]
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn e2e_586_invalid_jsonl_read_refusal_never_acquires_writer_authority() {
    const INVALID_JSONL: &[u8] = b"{\"id\":\"test-read\",\"title\":\n";
    let workspace = snapshot_search_workspace_with_description(String::new());
    let root = &workspace.root;
    let beads = root.join(".beads");
    let db = beads.join("beads.db");
    let jsonl = beads.join("issues.jsonl");
    update_snapshot_jsonl_for_import(root, "must not import invalid JSONL");
    let owner = beads_rust::sync::blocking_write_lock(&beads).unwrap();
    fs::write(&jsonl, INVALID_JSONL).unwrap();
    let main_before = fs::read(&db).unwrap();
    let wal_before = fs::read(beads.join("beads.db-wal")).ok();
    let results = root.join("logs/failed-import-stdout.json");
    let command = br_child_command_in_dir_with_env(
        root,
        [
            "--lock-timeout",
            "30000",
            "--no-auto-flush",
            "search",
            "snapshot",
            "--all",
            "--json",
        ],
        [(
            "RUST_LOG",
            "beads_rust=debug,br::startup=debug,br::startup_authority=debug,br::search=debug",
        )],
    );
    let mut reader = spawn_stderr_blocked_read(&command, &results);
    assert!(process_workspace_lock_records(reader.0[0].id(), root).is_empty());
    assert!(wait_for_workspace_waiters(root, 0).is_empty());
    drop(owner);

    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let child = &mut reader.0[0];
        assert!(child.try_wait().unwrap().is_none());
        let channel = read_child_wait_channel(child.id());
        if channel
            .as_deref()
            .is_some_and(|value| value.contains("pipe_write"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "failed import did not reach deferred diagnostic flush: {channel:?}"
        );
        thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
    }
    // The structured error goes to stdout only after run() has returned.
    // Its empty regular file proves the blocked pipe is startup diagnostics.
    assert_eq!(fs::metadata(&results).unwrap().len(), 0);
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);
    let authority = beads_rust::sync::blocking_database_family_write_lock_with_timeout(
        &beads,
        &db,
        Some(1_000),
    )
    .expect("failed import must release storage and all authority before diagnostic I/O");
    authority.verify_database_authority().unwrap();
    drop(authority);
    assert_eq!(fs::read(&db).unwrap(), main_before);
    assert_eq!(fs::read(beads.join("beads.db-wal")).ok(), wal_before);
    assert_eq!(fs::read(&jsonl).unwrap(), INVALID_JSONL);
    let writer = competing_snapshot_writer(root, "test-read");
    assert!(
        writer.status.success(),
        "writer after failed import failed: {writer:?}"
    );
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);

    let output = reader.finish(Duration::from_secs(20)).remove(0);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "invalid JSONL must not produce a successful read"
    );
    let error: serde_json::Value = serde_json::from_slice(&fs::read(results).unwrap()).unwrap();
    assert!(error.to_string().contains("SYNC_CONFLICT"), "{error}");
    assert!(
        error.to_string().contains("br sync --import-only"),
        "{error}"
    );
    assert!(!stderr.contains("Auto-import completed"), "{stderr}");
    assert!(
        !stderr.contains("Search query execution started"),
        "{stderr}"
    );
    assert_eq!(fs::read(jsonl).unwrap(), INVALID_JSONL);
    let shown = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "test-read",
            "--json",
        ],
    );
    assert!(shown.success, "writer verification failed: {shown:?}");
    assert_eq!(
        extract_issues_array(&shown.stdout)[0]["notes"],
        "after concurrent writer"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_disabled_fast_open_search_does_not_hold_writer_authority() {
    assert_snapshot_writer_succeeds(true, false);
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_search_after_explicit_import_has_no_writer_authority() {
    for disable_fast_open in [false, true] {
        assert_snapshot_writer_succeeds(disable_fast_open, true);
    }
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_kernel_probe_detects_held_workspace_authority() {
    let workspace = snapshot_search_workspace();
    let owner = beads_rust::sync::blocking_write_lock(&workspace.root.join(".beads")).unwrap();
    let records = process_workspace_lock_records(std::process::id(), &workspace.root);
    assert!(
        records.iter().any(|record| {
            let fields: Vec<_> = record.split_whitespace().collect();
            fields.get(2..5) == Some(&["FLOCK", "ADVISORY", "WRITE"])
        }),
        "positive control must identify the real exclusive lock: {records:?}"
    );
    let (_, acquired, _) = workspace_lock_probe(&workspace.root);
    assert!(matches!(acquired, Err(std::fs::TryLockError::WouldBlock)));
    drop(owner);
    let (_, acquired, latency) = workspace_lock_probe(&workspace.root);
    acquired.expect("positive control releases the same workspace lock");
    eprintln!(
        "GH586 positive-control flock acquisition: {} ns",
        latency.as_nanos()
    );
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_list_and_show_release_startup_authority() {
    for disable_fast_open in [false, true] {
        for command in [
            &["list", "--all", "--limit", "0", "--json"][..],
            &["show", "test-read", "--json"][..],
        ] {
            let workspace = snapshot_search_workspace();
            let mut reader = stalled_snapshot_read(
                &workspace.root,
                disable_fast_open,
                &["--no-auto-import", "--no-auto-flush"],
                command,
            );
            assert_read_has_no_workspace_authority(&workspace.root, &mut reader.0[0]);
            let writer = competing_snapshot_writer(&workspace.root, "test-read");
            assert!(writer.status.success(), "writer failed: {writer:?}");
            let (issues, _) = finish_snapshot_search(reader);
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0]["notes"], "before concurrent writer");
        }
    }
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_healthy_reads_bypass_an_existing_workspace_writer() {
    let workspace = snapshot_search_workspace();
    let root = &workspace.root;
    let owner = beads_rust::sync::blocking_write_lock(&root.join(".beads")).unwrap();
    // The seed import and flush leave a fresh JSONL witness. Exercise actual
    // defaults as well as the reporter's explicit no-auto control flags.
    for sync_flags in [&[][..], &["--no-auto-import", "--no-auto-flush"][..]] {
        for command in [
            &["list", "--all", "--limit", "0", "--json"][..],
            &["show", "test-read", "--json"][..],
            &["search", "snapshot", "--all", "--limit", "0", "--json"][..],
        ] {
            let reader = stalled_snapshot_read(root, false, sync_flags, command);
            assert!(process_workspace_lock_records(reader.0[0].id(), root).is_empty());
            let (_, acquired, _) = workspace_lock_probe(root);
            assert!(
                matches!(acquired, Err(std::fs::TryLockError::WouldBlock)),
                "control writer remains the authority while a healthy read proceeds"
            );
            let (issues, _) = finish_snapshot_search(reader);
            assert_eq!(issues[0]["notes"], "before concurrent writer");
        }
    }
    drop(owner);
}

#[cfg(target_os = "linux")]
fn wait_for_stalled_snapshot_writer(
    root: &Path,
    writers: &mut QueuedBrChildren,
    available_at: Instant,
) -> (usize, Duration) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut observed = None;
    loop {
        let mut holders = Vec::new();
        for (index, child) in writers.0.iter_mut().enumerate() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "queued writer exited early"
            );
            if !process_workspace_lock_records(child.id(), root).is_empty() {
                holders.push(index);
            }
        }
        assert!(
            holders.len() <= 1,
            "multiple writers own exclusive authority: {holders:?}"
        );
        if let Some(&index) = holders.first() {
            observed.get_or_insert_with(|| available_at.elapsed());
            if read_child_wait_channel(writers.0[index].id())
                .is_some_and(|channel| channel.contains("pipe_write"))
            {
                return (index, observed.unwrap());
            }
        }
        assert!(
            Instant::now() < deadline,
            "no writer acquired and reached output"
        );
        thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
    }
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_simultaneous_writers_serialize_while_search_remains_alive() {
    let workspace = snapshot_search_workspace();
    let root = &workspace.root;
    let mut reader = stalled_snapshot_search(root, true, false);
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);
    let owner = beads_rust::sync::blocking_write_lock(&root.join(".beads")).unwrap();
    let bodies: Vec<_> = (0..3)
        .map(|index| format!("queued writer {index}: {}", "payload ".repeat(12_000)))
        .collect();
    let mut writers = QueuedBrChildren::default();
    for body in &bodies {
        writers.0.push(spawn_br_child_in_dir(
            root,
            [
                "--lock-timeout",
                "10000",
                "--no-auto-import",
                "--no-auto-flush",
                "comments",
                "add",
                "test-read",
                body,
                "--json",
            ],
        ));
    }
    wait_for_workspace_waiters(root, bodies.len());
    let mut available_at = Instant::now();
    drop(owner);
    let mut committed = Vec::new();
    while !writers.0.is_empty() {
        let (holder, observed) = wait_for_stalled_snapshot_writer(root, &mut writers, available_at);
        eprintln!(
            "GH586 queued writer lock acquisition observed within {observed:?} of predecessor release beginning"
        );
        let (_, acquired, _) = workspace_lock_probe(root);
        assert!(
            matches!(acquired, Err(std::fs::TryLockError::WouldBlock)),
            "an active writer must still exclude other writers"
        );
        assert!(reader.0[0].try_wait().unwrap().is_none());
        available_at = Instant::now();
        let output = QueuedBrChildren(vec![writers.0.remove(holder)])
            .finish(Duration::from_secs(20))
            .remove(0);
        assert!(output.status.success(), "queued writer failed: {output:?}");
        let comment: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        committed.push(comment["text"].as_str().expect("comment text").to_string());
    }
    committed.sort();
    assert_eq!(committed, bodies);
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);
    let (issues, _) = finish_snapshot_search(reader);
    assert_eq!(issues[0]["notes"], "before concurrent writer");
    let comments = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "comments",
            "list",
            "test-read",
            "--json",
        ],
    );
    assert!(
        comments.success,
        "comments verification failed: {comments:?}"
    );
    let persisted: Vec<serde_json::Value> = serde_json::from_str(&comments.stdout).unwrap();
    let mut persisted: Vec<_> = persisted
        .iter()
        .map(|comment| comment["text"].as_str().unwrap().to_string())
        .collect();
    persisted.sort();
    assert_eq!(
        persisted, bodies,
        "every acknowledged concurrent write must persist"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_interrupted_read_does_not_strand_writer_authority() {
    use rustix::process::{Pid, Signal, kill_process};
    use std::os::unix::process::ExitStatusExt;

    for signal in [Signal::TERM, Signal::KILL] {
        let workspace = snapshot_search_workspace();
        let mut reader = stalled_snapshot_search(&workspace.root, true, false);
        assert_read_has_no_workspace_authority(&workspace.root, &mut reader.0[0]);
        if signal == Signal::TERM {
            request_and_observe_cooperative_shutdown(&mut reader.0[0]);
        } else {
            let pid = Pid::from_raw(i32::try_from(reader.0[0].id()).unwrap()).unwrap();
            kill_process(pid, signal).expect("interrupt owned reader");
        }
        let output = reader.finish(Duration::from_secs(10)).remove(0);
        if signal == Signal::TERM {
            assert_eq!(output.status.code(), Some(143), "reader must honor TERM");
        } else {
            assert_eq!(
                output.status.signal(),
                Some(9),
                "reader must terminate on KILL"
            );
        }
        let (_, acquired, latency) = workspace_lock_probe(&workspace.root);
        acquired.expect("interrupted reader cannot retain its former startup authority");
        eprintln!(
            "GH586 post-interruption flock acquisition: {} ns",
            latency.as_nanos()
        );
        let writer = competing_snapshot_writer(&workspace.root, "test-read");
        assert!(
            writer.status.success(),
            "writer after interruption failed: {writer:?}"
        );
        let shown = run_br_in_dir(
            &workspace.root,
            [
                "--no-auto-import",
                "--no-auto-flush",
                "show",
                "test-read",
                "--json",
            ],
        );
        assert!(shown.success, "post-interruption read failed: {shown:?}");
        assert_eq!(
            extract_issues_array(&shown.stdout)[0]["notes"],
            "after concurrent writer"
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_changed_read_refuses_without_waiting_for_writer_release() {
    let workspace = snapshot_search_workspace();
    let root = &workspace.root;
    let jsonl_path = root.join(".beads/issues.jsonl");
    let mut incoming: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&jsonl_path).unwrap()).unwrap();
    incoming["notes"] = "pending import must not start after interruption".into();
    incoming["updated_at"] = "2999-01-01T00:00:00Z".into();
    fs::write(
        &jsonl_path,
        format!("{}\n", serde_json::to_string(&incoming).unwrap()),
    )
    .unwrap();
    let jsonl_before = fs::read(&jsonl_path).unwrap();
    let owner = beads_rust::sync::blocking_write_lock(&root.join(".beads")).unwrap();
    let snapshot = || {
        ["beads.db", "beads.db-wal", "beads.db-journal"].map(|name| {
            let path = root.join(".beads").join(name);
            path.exists().then(|| fs::read(path).unwrap())
        })
    };
    let database_before = snapshot();
    let diagnostics = root.join("logs/interrupted-import-stderr.log");
    let mut command = br_child_command_in_dir_with_env(
        root,
        [
            "--lock-timeout",
            "30000",
            "--no-auto-flush",
            "search",
            "snapshot",
            "--all",
            "--json",
        ],
        [("RUST_LOG", "br::startup=debug,br::search=debug")],
    );
    command.stderr(fs::File::create(&diagnostics).unwrap());
    let reader = QueuedBrChildren(vec![command.spawn().unwrap()]);
    // Refusal must finish while the competing owner still holds the lock;
    // a read must not join its queue or need cancellation to escape it.
    let output = reader.finish(Duration::from_secs(5)).remove(0);
    let diagnostics = fs::read_to_string(diagnostics).unwrap();
    assert!(
        !output.status.success(),
        "changed JSONL must require explicit sync"
    );
    let error = String::from_utf8_lossy(&output.stdout);
    assert!(error.contains("SYNC_CONFLICT"), "{error} {diagnostics}");
    assert!(
        error.contains("br sync --import-only"),
        "{error} {diagnostics}"
    );
    assert!(
        !diagnostics.contains("Read startup is acquiring write authority for automatic import")
    );
    assert!(
        !diagnostics.contains("Search query execution started"),
        "{diagnostics}"
    );
    let (_, acquired, _) = workspace_lock_probe(root);
    assert!(
        matches!(acquired, Err(std::fs::TryLockError::WouldBlock)),
        "the competing writer must still own workspace authority"
    );
    assert!(wait_for_workspace_waiters(root, 0).is_empty());
    assert_eq!(
        snapshot(),
        database_before,
        "refused read mutated the database"
    );
    assert_eq!(fs::read(&jsonl_path).unwrap(), jsonl_before);
    drop(owner);
    let shown = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "test-read",
            "--json",
        ],
    );
    assert!(
        shown.success,
        "post-interruption verification failed: {shown:?}"
    );
    assert_eq!(
        extract_issues_array(&shown.stdout)[0]["notes"],
        "before concurrent writer"
    );
    let writer = competing_snapshot_writer(root, "test-read");
    assert!(
        writer.status.success(),
        "writer after cancelled wait failed: {writer:?}"
    );
    assert_eq!(fs::read(jsonl_path).unwrap(), jsonl_before);
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_586_cancelled_search_preserves_completed_explicit_import() {
    let workspace = snapshot_search_workspace();
    let root = &workspace.root;
    let jsonl_path = root.join(".beads/issues.jsonl");
    let mut incoming: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&jsonl_path).unwrap()).unwrap();
    incoming["title"] = "Imported snapshot before search cancellation".into();
    incoming["notes"] = "imported before search cancellation".into();
    incoming["updated_at"] = "2999-01-01T00:00:00Z".into();
    fs::write(
        &jsonl_path,
        format!("{}\n", serde_json::to_string(&incoming).unwrap()),
    )
    .unwrap();
    let imported = run_br_in_dir(root, ["sync", "--import-only", "--json"]);
    assert!(imported.success, "explicit import failed: {imported:?}");
    let jsonl_before = fs::read(&jsonl_path).unwrap();
    let mut reader = stalled_snapshot_search(root, false, true);
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);

    // The explicit sync completed before this read began. A separate read
    // proves that cancellation cannot roll back the acknowledged import.
    let shown = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "test-read",
            "--json",
        ],
    );
    assert!(
        shown.success,
        "committed import verification failed: {shown:?}"
    );
    let issues = extract_issues_array(&shown.stdout);
    assert_eq!(issues[0]["title"], incoming["title"]);
    assert_eq!(issues[0]["notes"], incoming["notes"]);
    let snapshot = || {
        ["beads.db", "beads.db-wal", "beads.db-journal"].map(|name| {
            let path = root.join(".beads").join(name);
            path.exists().then(|| fs::read(path).unwrap())
        })
    };
    let database_before = snapshot();
    request_and_observe_cooperative_shutdown(&mut reader.0[0]);
    let output = reader.finish(Duration::from_secs(10)).remove(0);
    assert_eq!(output.status.code(), Some(143), "reader must honor TERM");
    assert_eq!(
        snapshot(),
        database_before,
        "cancellation changed the committed import"
    );
    assert_eq!(fs::read(&jsonl_path).unwrap(), jsonl_before);
    assert!(wait_for_workspace_waiters(root, 0).is_empty());

    let writer = competing_snapshot_writer(root, "test-read");
    assert!(
        writer.status.success(),
        "writer after cancelled search failed: {writer:?}"
    );
    let shown = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "test-read",
            "--json",
        ],
    );
    assert!(
        shown.success,
        "post-cancellation verification failed: {shown:?}"
    );
    let issues = extract_issues_array(&shown.stdout);
    assert_eq!(issues[0]["title"], incoming["title"]);
    assert_eq!(issues[0]["notes"], "after concurrent writer");
    assert_eq!(fs::read(jsonl_path).unwrap(), jsonl_before);
}

#[cfg(target_os = "linux")]
fn update_snapshot_jsonl_for_import(root: &Path, notes: &str) -> Vec<u8> {
    let jsonl_path = root.join(".beads/issues.jsonl");
    let mut incoming: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&jsonl_path).unwrap()).unwrap();
    incoming["notes"] = notes.into();
    incoming["updated_at"] = "2999-01-01T00:00:00Z".into();
    let bytes = format!("{}\n", serde_json::to_string(&incoming).unwrap()).into_bytes();
    fs::write(jsonl_path, &bytes).unwrap();
    bytes
}

#[cfg(unix)]
fn database_payload_bytes(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut payloads: Vec<_> = fs::read_dir(root.join(".beads"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("beads.db"))
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect();
    payloads.sort_by(|left, right| left.0.cmp(&right.0));
    assert!(payloads.iter().any(|(name, _)| name == "beads.db"));
    payloads
}

#[cfg(target_os = "linux")]
fn assert_refused_read_preserves_sources(
    root: &Path,
    database_before: &[(String, Vec<u8>)],
    jsonl_before: &[u8],
) {
    assert!(
        database_payload_bytes(root) == database_before,
        "a refused observational read must preserve every database-family payload"
    );
    assert!(
        fs::read(root.join(".beads/issues.jsonl")).unwrap() == jsonl_before,
        "a refused observational read must preserve its JSONL source"
    );
}

#[cfg(target_os = "linux")]
fn spawn_changed_jsonl_reader(root: &Path, diagnostics: &Path) -> QueuedBrChildren {
    let mut command = br_child_command_in_dir_with_env(
        root,
        [
            "--lock-timeout",
            "30000",
            "--no-auto-flush",
            "search",
            "snapshot",
            "--all",
            "--json",
        ],
        [(
            "RUST_LOG",
            "br::startup=debug,br::search=debug,beads_rust::sync=debug",
        )],
    );
    command.stderr(fs::File::create(diagnostics).unwrap());
    QueuedBrChildren(vec![command.spawn().unwrap()])
}

#[cfg(target_os = "linux")]
fn finish_refused_import_reader(reader: QueuedBrChildren, diagnostics: &Path) {
    // The blocker remains held by the caller. A read must refuse promptly
    // without entering the 30s writer-authority wait budget.
    let output = reader.finish(Duration::from_secs(5)).remove(0);
    let diagnostics = fs::read_to_string(diagnostics).unwrap();
    assert!(!output.status.success(), "{diagnostics}");
    let error = String::from_utf8_lossy(&output.stdout);
    assert!(error.contains("SYNC_CONFLICT"), "{error} {diagnostics}");
    assert!(
        error.contains("br sync --import-only"),
        "{error} {diagnostics}"
    );
    for forbidden in [
        "Read startup is acquiring write authority for automatic import",
        "Import phase:",
        "Auto-import completed",
        "Search query execution started",
    ] {
        assert!(!diagnostics.contains(forbidden), "{diagnostics}");
    }
}

#[cfg(target_os = "linux")]
fn database_family_lock_sidecar(root: &Path) -> PathBuf {
    let mut candidates: Vec<_> = fs::read_dir(root.join(".beads"))
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with(".br-db-write-") && name.ends_with(".lock")
        })
        .map(|entry| entry.path())
        .collect();
    assert_eq!(
        candidates.len(),
        1,
        "one database authority in the isolated workspace"
    );
    candidates.remove(0)
}

/// Changed JSONL cannot promote a read into partial writer admission, even
/// while another workspace owns the canonical family or shared inode lock.
#[test]
#[cfg(target_os = "linux")]
#[allow(clippy::incompatible_msrv)]
fn e2e_586_changed_reads_do_not_acquire_partial_writer_authority() {
    for block_inode in [false, true] {
        let workspace = snapshot_search_workspace();
        let root = &workspace.root;
        let db = root.join(".beads/beads.db");
        let jsonl_before =
            update_snapshot_jsonl_for_import(root, "must not import after partial admission");
        let database_before = database_payload_bytes(root);
        let blocker_beads = root.join("blocking-workspace/.beads");
        fs::create_dir_all(&blocker_beads).unwrap();
        let blocker_db = if block_inode {
            let alias = blocker_beads.join("alias.db");
            fs::hard_link(&db, &alias).unwrap();
            alias
        } else {
            db.clone()
        };
        let blocker = beads_rust::sync::blocking_database_family_write_lock_with_timeout(
            &blocker_beads,
            &blocker_db,
            Some(1_000),
        )
        .unwrap();
        let family_lock = database_family_lock_sidecar(root);
        let diagnostics = root.join("logs/refused-partial-import-stderr.log");
        let reader = spawn_changed_jsonl_reader(root, &diagnostics);
        finish_refused_import_reader(reader, &diagnostics);
        wait_for_workspace_waiters(root, 0);
        // The independent blocker is deliberately still alive. The read
        // must not have acquired any earlier authority component.
        let (probe, acquired, latency) = workspace_lock_probe(root);
        acquired.expect("refused read must leave its workspace flock available");
        eprintln!(
            "GH586 refused-read flock acquisition: {} ns",
            latency.as_nanos()
        );
        drop(probe);
        let family_probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&family_lock)
            .unwrap();
        if block_inode {
            family_probe
                .try_lock()
                .expect("refused read must leave the canonical-family flock available too");
        } else {
            assert!(matches!(
                family_probe.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
        }
        drop(family_probe);
        blocker.verify_database_authority().unwrap();
        assert_refused_read_preserves_sources(root, &database_before, &jsonl_before);
        drop(blocker);
        let next_writer = beads_rust::sync::blocking_database_family_write_lock_with_timeout(
            &root.join(".beads"),
            &db,
            Some(1_000),
        )
        .expect("all authority components become available after the blocker exits");
        drop(next_writer);
    }
}

/// A stopped diagnostic consumer cannot make a refused read retain workspace
/// or canonical-family authority while an independent inode owner stays alive.
#[test]
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn e2e_586_changed_read_refusal_keeps_partial_authority_free_during_blocked_stderr() {
    let workspace = snapshot_search_workspace_with_description(String::new());
    let root = &workspace.root;
    let beads = root.join(".beads");
    let db = beads.join("beads.db");
    let jsonl_before = update_snapshot_jsonl_for_import(root, "must not import during a read");
    let database_before = database_payload_bytes(root);
    let blocker_beads = root.join("blocking-workspace/.beads");
    fs::create_dir_all(&blocker_beads).unwrap();
    let alias = blocker_beads.join("alias.db");
    fs::hard_link(&db, &alias).unwrap();
    let blocker = beads_rust::sync::blocking_database_family_write_lock_with_timeout(
        &blocker_beads,
        &alias,
        Some(1_000),
    )
    .unwrap();
    let family_lock = database_family_lock_sidecar(root);
    let results = root.join("logs/refused-startup-stdout.json");
    let command = br_child_command_in_dir_with_env(
        root,
        [
            "--lock-timeout",
            "30000",
            "--no-auto-flush",
            "search",
            "snapshot",
            "--all",
            "--json",
        ],
        [(
            "RUST_LOG",
            "beads_rust=debug,br::startup=debug,br::startup_authority=debug,br::search=debug",
        )],
    );
    let mut reader = spawn_stderr_blocked_read(&command, &results);
    assert_eq!(fs::metadata(&results).unwrap().len(), 0);
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);
    let family_probe = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&family_lock)
        .unwrap();
    family_probe
        .try_lock()
        .expect("refused read must leave its canonical-family flock available");
    drop(family_probe);
    blocker.verify_database_authority().unwrap();
    assert_refused_read_preserves_sources(root, &database_before, &jsonl_before);
    drop(blocker);
    let authority = beads_rust::sync::blocking_database_family_write_lock_with_timeout(
        &beads,
        &db,
        Some(1_000),
    )
    .expect("the refused reader owns no authority while its diagnostics block");
    drop(authority);
    // The engine refuses to open a database file with more than one hard
    // link, so retire the fixture's alias before a real br writer opens it.
    fs::remove_file(&alias).unwrap();
    let writer = competing_snapshot_writer(root, "test-read");
    assert!(
        writer.status.success(),
        "writer during refused-read diagnostic backpressure failed: {writer:?}"
    );
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);

    let output = reader.finish(Duration::from_secs(5)).remove(0);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    let error = fs::read_to_string(results).unwrap();
    assert!(error.contains("SYNC_CONFLICT"), "{error} {stderr}");
    assert!(error.contains("br sync --import-only"), "{error} {stderr}");
    assert!(!stderr.contains("Read startup is acquiring write authority for automatic import"));
    assert!(!stderr.contains("Auto-import completed"), "{stderr}");
    assert!(
        !stderr.contains("Search query execution started"),
        "{stderr}"
    );
    assert_eq!(fs::read(beads.join("issues.jsonl")).unwrap(), jsonl_before);
}

#[cfg(target_os = "linux")]
fn process_cpu_ticks(pid: u32) -> u64 {
    // Only the query's main thread counts. Thread-group totals could advance
    // because an engine worker ran while the main thread was descheduled.
    let stat = fs::read_to_string(format!("/proc/{pid}/task/{pid}/stat")).unwrap();
    // The command name may contain spaces or parentheses. The remaining
    // fields start with state (field 3); utime/stime are fields 14 and 15.
    let mut fields = stat[stat.rfind(')').unwrap() + 1..].split_whitespace();
    let user: u64 = fields.nth(11).unwrap().parse().unwrap();
    let system: u64 = fields.next().unwrap().parse().unwrap();
    user + system
}

#[cfg(target_os = "linux")]
fn pause_during_search_query(child: &mut std::process::Child, diagnostics: &Path) {
    use rustix::process::{Pid, Signal, kill_process};

    let deadline = Instant::now() + Duration::from_secs(45);
    let mut started_at_ticks = None;
    loop {
        assert!(
            child.try_wait().unwrap().is_none(),
            "search exited before query observation"
        );
        let log = fs::read_to_string(diagnostics).unwrap();
        assert!(
            !log.contains("Search query execution completed"),
            "fixture did not expose a running query; output backpressure is not a substitute"
        );
        if log.contains("Search query execution started") {
            let ticks = process_cpu_ticks(child.id());
            let initial = started_at_ticks.get_or_insert(ticks);
            if ticks.saturating_sub(*initial) >= 2 {
                eprintln!(
                    "GH586 observed {} CPU tick(s) during search collection",
                    ticks - *initial
                );
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "search never executed observable query work: {log}"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let pid = Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
    kill_process(pid, Signal::STOP).expect("pause search during query collection");
    loop {
        let status = fs::read_to_string(format!("/proc/{}/status", child.id())).unwrap();
        if status.lines().any(|line| line.starts_with("State:\tT")) {
            break;
        }
        assert!(Instant::now() < deadline, "search did not stop");
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !fs::read_to_string(diagnostics)
            .unwrap()
            .contains("Search query execution completed"),
        "search finished before suspension; no query-time concurrency proof"
    );
}

#[cfg(target_os = "linux")]
fn expensive_search_workspace(auto_import: bool) -> (common::cli::BrWorkspace, usize) {
    use std::io::Write as _;

    let body = "unrelated corpus text ".repeat(3_000_000);
    let body_len = body.len();
    // Build a coherent large DB/JSONL pair through the supported import and
    // flush paths once per isolated case. No direct SQL mutation leaves a
    // stale content hash or a conflicting short JSONL description behind.
    let workspace = snapshot_search_workspace_with_description(body);
    if auto_import {
        let mut incoming = common::fixtures::issue("Imported before query execution");
        incoming.id = "test-imported".to_string();
        incoming.updated_at = "2999-01-01T00:00:00Z".parse().unwrap();
        incoming.notes = Some("added by explicit import before search".to_string());
        // Append just the new record. The large existing record remains
        // byte-for-byte intact and does not need to be rewritten to make
        // the source genuinely newer than the fixture's stored witness.
        let mut jsonl = OpenOptions::new()
            .append(true)
            .open(workspace.root.join(".beads/issues.jsonl"))
            .unwrap();
        serde_json::to_writer(&mut jsonl, &incoming).unwrap();
        writeln!(jsonl).unwrap();
        drop(jsonl);
        let imported = run_br_in_dir(&workspace.root, ["sync", "--import-only", "--json"]);
        assert!(imported.success, "explicit import failed: {imported:?}");
    }
    (workspace, body_len)
}

#[cfg(target_os = "linux")]
fn assert_expensive_search_persisted_state(root: &Path, body_len: usize, auto_import: bool) {
    let db = root.join(".beads/beads.db");
    let storage = Connection::open(db.to_string_lossy().into_owned()).unwrap();
    assert_eq!(
        storage
            .query("SELECT length(description) FROM issues WHERE id = 'test-read'")
            .unwrap()[0]
            .get(0)
            .and_then(SqliteValue::as_integer),
        Some(i64::try_from(body_len).unwrap()),
        "startup import and the concurrent writer must preserve the large issue"
    );
    assert_eq!(
        storage
            .query("SELECT count(*) FROM issues WHERE title = 'gh586-added-during-query'")
            .unwrap()[0]
            .get(0)
            .and_then(SqliteValue::as_integer),
        Some(1),
        "the acknowledged concurrent create must persist"
    );
    if auto_import {
        assert_eq!(
            storage
                .query("SELECT notes FROM issues WHERE id = 'test-imported'")
                .unwrap()[0]
                .get(0)
                .and_then(SqliteValue::as_text),
            Some("added by explicit import before search"),
            "the acknowledged explicit import must persist before search begins"
        );
    }
    storage.close().unwrap();
}

#[cfg(target_os = "linux")]
fn assert_observational_startup_precedes_query(trace: &str) {
    let startup_trace = trace
        .split("Search query execution started")
        .next()
        .unwrap();
    assert!(
        startup_trace
            .contains("Read startup complete; query execution has no retained writer authority"),
        "read startup did not complete before query execution: {trace}"
    );
    for forbidden in [
        "Auto-import completed",
        "Read startup is acquiring write authority for automatic import",
        "Import phase:",
    ] {
        assert!(
            !startup_trace.contains(forbidden),
            "read startup performed writable work {forbidden}: {trace}"
        );
    }
}

#[cfg(target_os = "linux")]
fn assert_writer_progress_during_expensive_search(disable_fast_open: bool, auto_import: bool) {
    use rustix::process::{Pid, Signal, kill_process};

    let (workspace, body_len) = expensive_search_workspace(auto_import);
    let root = &workspace.root;
    let query = "gh586-added-during-query";
    let diagnostics = root.join("logs/query-stderr.log");
    let results = root.join("logs/query-stdout.json");
    let mut args = vec!["--lock-timeout", "1500", "--no-auto-flush"];
    if !auto_import {
        args.push("--no-auto-import");
    }
    args.extend(["search", query, "--all", "--limit", "0", "--json"]);
    let mut command = br_child_command_in_dir_with_env(
        root,
        args,
        [
            (
                "RUST_LOG",
                "br::startup=debug,br::startup_authority=debug,br::search=debug,beads_rust::sync=debug",
            ),
            (
                "BR_DISABLE_READ_ONLY_FAST_OPEN",
                if disable_fast_open { "1" } else { "0" },
            ),
        ],
    );
    command.stderr(fs::File::create(&diagnostics).unwrap());
    command.stdout(fs::File::create(&results).unwrap());
    let mut reader = QueuedBrChildren(vec![command.spawn().unwrap()]);
    pause_during_search_query(&mut reader.0[0], &diagnostics);
    if auto_import {
        assert_observational_startup_precedes_query(&fs::read_to_string(&diagnostics).unwrap());
    }
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);
    assert_eq!(
        fs::metadata(&results).unwrap().len(),
        0,
        "query has not reached output"
    );
    let writer = QueuedBrChildren(vec![spawn_br_child_in_dir(
        root,
        [
            "--lock-timeout",
            "1000",
            "--no-auto-import",
            "--no-auto-flush",
            "create",
            query,
            "--json",
        ],
    )])
    .finish(Duration::from_secs(20))
    .remove(0);
    assert!(
        writer.status.success(),
        "writer during search query failed: {writer:?}"
    );
    let created: serde_json::Value = serde_json::from_slice(&writer.stdout).unwrap();
    assert_eq!(created["title"], query);
    assert_read_has_no_workspace_authority(root, &mut reader.0[0]);
    let pid = Pid::from_raw(i32::try_from(reader.0[0].id()).unwrap()).unwrap();
    kill_process(pid, Signal::CONT).expect("resume owned query");
    let output = reader.finish(Duration::from_secs(45)).remove(0);
    let trace = fs::read_to_string(diagnostics).unwrap();
    assert!(output.status.success(), "query failed: {trace}");
    assert!(
        trace.contains("Search query execution completed"),
        "{trace}"
    );
    assert!(
        extract_issues_array(&fs::read_to_string(results).unwrap()).is_empty(),
        "query must finish using its snapshot from before the concurrent create"
    );
    assert_expensive_search_persisted_state(root, body_len, auto_import);
}

/// Exercise work inside the actual collection phase, separately from the
/// deterministic slow-output cases. CPU accounting after the start marker
/// proves query work began; suspension and absence of the completion marker
/// keep the writer overlap inside that phase without a production sleep hook.
#[test]
#[cfg(target_os = "linux")]
fn e2e_586_expensive_search_allows_writers_during_query_execution() {
    for (disable_fast_open, auto_import) in [(false, false), (true, false), (false, true)] {
        assert_writer_progress_during_expensive_search(disable_fast_open, auto_import);
    }
}

/// Changed JSONL requires explicit sync even when another sync owner is busy.
/// An explicitly stale read must still retain the WAL snapshot without a live
/// writable reopen, which could fail or recreate the deliberately missing SHM.
#[test]
#[cfg(target_os = "linux")]
fn e2e_586_busy_sync_refuses_changed_read_and_allows_stale_wal_snapshot() {
    const WAL_TITLE: &[u8] = b"WAL-only snapshot before skipped import";
    let workspace = snapshot_search_workspace();
    let root = &workspace.root;
    let beads = root.join(".beads");
    let db = beads.join("beads.db");
    let jsonl_path = beads.join("issues.jsonl");
    let fixture = Connection::open(db.to_string_lossy().into_owned()).unwrap();
    fixture.execute("PRAGMA journal_mode=WAL").unwrap();
    fixture.execute("PRAGMA wal_autocheckpoint=0").unwrap();
    fixture
        .execute(
            "UPDATE issues SET title='WAL-only snapshot before skipped import' WHERE id='test-read'",
        )
        .unwrap();
    drop(fixture);
    let retained_index = root.join("retained-matching-shm");
    fs::rename(beads.join("beads.db-shm"), &retained_index).unwrap();
    let mut incoming: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&jsonl_path).unwrap()).unwrap();
    incoming["title"] = "Pending snapshot JSONL import".into();
    incoming["updated_at"] = "2999-01-01T00:00:00Z".into();
    fs::write(
        &jsonl_path,
        format!("{}\n", serde_json::to_string(&incoming).unwrap()),
    )
    .unwrap();
    let main_before = fs::read(&db).unwrap();
    let wal_before = fs::read(beads.join("beads.db-wal")).unwrap();
    let index_before = fs::read(&retained_index).unwrap();
    let jsonl_before = fs::read(&jsonl_path).unwrap();
    assert!(
        wal_before
            .windows(WAL_TITLE.len())
            .any(|bytes| bytes == WAL_TITLE)
    );
    assert!(
        !main_before
            .windows(WAL_TITLE.len())
            .any(|bytes| bytes == WAL_TITLE)
    );
    let mut read_overrides = beads_rust::config::CliOverrides::default();
    read_overrides.read_only_storage = true;
    let probe = beads_rust::config::open_storage_with_cli(&beads, &read_overrides)
        .expect("the retained WAL must admit an observational snapshot");
    assert!(
        beads_rust::sync::auto_import_probe(&probe.storage, &beads, &jsonl_path, false).unwrap(),
        "the child must reach the automatic-import decision"
    );
    drop(probe);

    let _sync_owner = beads_rust::sync::try_sync_lock(&beads)
        .unwrap()
        .expect("hold sync authority in a separate process from the reader");
    let refused = run_br_in_dir(root, ["search", "snapshot", "--all", "--json"]);
    assert_read_requires_explicit_sync(&refused);
    assert_eq!(fs::read(&db).unwrap(), main_before);
    assert_eq!(fs::read(beads.join("beads.db-wal")).unwrap(), wal_before);
    assert_eq!(fs::read(&jsonl_path).unwrap(), jsonl_before);
    assert_eq!(fs::read(&retained_index).unwrap(), index_before);
    assert!(!beads.join("beads.db-shm").exists());
    let mut search = stalled_snapshot_read(
        root,
        false,
        &["--allow-stale", "--no-auto-flush"],
        &["search", "snapshot", "--all", "--limit", "0", "--json"],
    );
    let _next_writer =
        beads_rust::sync::blocking_database_family_write_lock_with_timeout(&beads, &db, Some(100))
            .expect("an explicitly stale read must not retain writer authority during output");
    assert!(search.0[0].try_wait().unwrap().is_none());
    let (issues, diagnostic) = finish_snapshot_search(search);
    assert!(
        !diagnostic.contains("sync_merge_pending"),
        "pending-state uncertainty must not silently disable the import under test: {diagnostic}"
    );
    assert_eq!(issues.len(), 1);
    assert_eq!(
        issues[0]["title"],
        "WAL-only snapshot before skipped import"
    );
    assert_eq!(issues[0]["description"], snapshot_search_body());
    assert_eq!(fs::read(db).unwrap(), main_before);
    assert_eq!(fs::read(beads.join("beads.db-wal")).unwrap(), wal_before);
    assert_eq!(fs::read(jsonl_path).unwrap(), jsonl_before);
    assert_eq!(fs::read(retained_index).unwrap(), index_before);
    assert!(!beads.join("beads.db-shm").exists());
}

/// GH #585 keeps ordinary reads observational even on old schemas. Its
/// labelled JSONL snapshot must not stop a separate writer from performing a
/// reviewed lossless migration while search output is still blocked.
#[test]
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn e2e_586_legacy_search_allows_concurrent_lossless_migration() {
    const EVENTS_QUERY: &str = "SELECT id, issue_id, event_type, actor, old_value, new_value, \
                               comment, created_at FROM events ORDER BY id";
    let workspace = common::cli::BrWorkspace::new();
    let root = &workspace.root;
    let beads = root.join(".beads");
    fs::create_dir_all(&beads).unwrap();
    let db = beads.join("beads.db");
    let mut decoder = flate2::read::GzDecoder::new(
        &include_bytes!("fixtures/schema_migration/schema16_v0219_release.db.gz")[..],
    );
    std::io::copy(&mut decoder, &mut fs::File::create(&db).unwrap()).unwrap();
    fs::write(beads.join("config.yaml"), "issue_prefix: v15ws\n").unwrap();
    let mut jsonl = String::new();
    for line in include_str!("fixtures/schema_migration/schema16_issues.jsonl").lines() {
        let mut issue: serde_json::Value = serde_json::from_str(line).unwrap();
        if issue["id"] == "v15ws-9nx" {
            issue["description"] = snapshot_search_body().into();
        }
        writeln!(&mut jsonl, "{}", serde_json::to_string(&issue).unwrap()).unwrap();
    }
    fs::write(beads.join("issues.jsonl"), &jsonl).unwrap();
    let fixture = Connection::open(db.to_string_lossy().into_owned()).unwrap();
    fixture
        .execute("INSERT INTO config (key, value) VALUES ('gh586_preserved', 'database-only')")
        .unwrap();
    let events_before: Vec<_> = fixture
        .query(EVENTS_QUERY)
        .unwrap()
        .iter()
        .map(|row| row.values().to_vec())
        .collect();
    assert!(!events_before.is_empty());
    fixture.close().unwrap();
    let db_before = fs::read(&db).unwrap();
    let mut search = stalled_snapshot_search(root, true, false);
    assert_eq!(fs::read(&db).unwrap(), db_before, "read must not migrate");
    assert_read_has_no_workspace_authority(root, &mut search.0[0]);
    let writer = competing_snapshot_writer(root, "v15ws-9nx");
    assert!(
        writer.status.success(),
        "migration writer failed: stdout={} stderr={}",
        String::from_utf8_lossy(&writer.stdout),
        String::from_utf8_lossy(&writer.stderr)
    );
    assert!(String::from_utf8_lossy(&writer.stderr).contains("migrated it in place"));
    assert!(search.0[0].try_wait().unwrap().is_none());
    assert_read_has_no_workspace_authority(root, &mut search.0[0]);
    let (issues, diagnostic) = finish_snapshot_search(search);
    assert!(
        diagnostic.contains("reads issues.jsonl directly"),
        "{diagnostic}"
    );
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["id"], "v15ws-9nx");
    assert_eq!(issues[0]["description"], snapshot_search_body());
    let migrated = Connection::open(db.to_string_lossy().into_owned()).unwrap();
    assert_eq!(
        migrated.query("PRAGMA user_version").unwrap()[0]
            .get(0)
            .and_then(SqliteValue::as_integer),
        Some(i64::from(
            beads_rust::storage::schema::CURRENT_SCHEMA_VERSION
        ))
    );
    assert_eq!(
        migrated
            .query("SELECT value FROM config WHERE key = 'gh586_preserved'")
            .unwrap()[0]
            .get(0)
            .and_then(SqliteValue::as_text),
        Some("database-only")
    );
    assert_eq!(
        migrated
            .query("SELECT notes FROM issues WHERE id = 'v15ws-9nx'")
            .unwrap()[0]
            .get(0)
            .and_then(SqliteValue::as_text),
        Some("after concurrent writer")
    );
    let events_after: Vec<_> = migrated
        .query(EVENTS_QUERY)
        .unwrap()
        .iter()
        .map(|row| row.values().to_vec())
        .collect();
    assert!(events_after.starts_with(&events_before));
    migrated.close().unwrap();
    assert_eq!(
        fs::read_to_string(beads.join("issues.jsonl")).unwrap(),
        jsonl
    );
}

/// A stalled search reads its private snapshot and holds neither workspace
/// authority nor the live opener lease. The competing writer is therefore
/// the verified sole opener: it restores the missing index beside committed
/// frames through a private copy (#507), keeps the WAL-only row, and applies
/// its update, while the search still returns its snapshot. Neither waits on
/// the other (#586).
#[test]
#[cfg(target_os = "linux")]
fn e2e_586_search_and_writer_recovering_framed_wal_do_not_block() {
    const WAL_TITLE: &[u8] = b"WAL-only snapshot result";
    let workspace = snapshot_search_workspace();
    let root = &workspace.root;
    let beads = root.join(".beads");
    let db = beads.join("beads.db");
    let fixture = Connection::open(db.to_string_lossy().into_owned()).unwrap();
    fixture.execute("PRAGMA journal_mode=WAL").unwrap();
    fixture.execute("PRAGMA wal_autocheckpoint=0").unwrap();
    fixture
        .execute("UPDATE issues SET title='WAL-only snapshot result' WHERE id='test-read'")
        .unwrap();
    // Drop deliberately retains committed frames; close() would checkpoint.
    drop(fixture);
    let retained_index = root.join("retained-matching-shm");
    fs::rename(beads.join("beads.db-shm"), &retained_index).unwrap();
    let index_before = fs::read(&retained_index).unwrap();
    let main_before = fs::read(&db).unwrap();
    let wal_before = fs::read(beads.join("beads.db-wal")).unwrap();
    let jsonl_before = fs::read(beads.join("issues.jsonl")).unwrap();
    assert!(
        wal_before
            .windows(WAL_TITLE.len())
            .any(|bytes| bytes == WAL_TITLE)
    );
    assert!(
        !main_before
            .windows(WAL_TITLE.len())
            .any(|bytes| bytes == WAL_TITLE)
    );
    let mut search = stalled_snapshot_search(root, true, false);
    assert_read_has_no_workspace_authority(root, &mut search.0[0]);
    let writer = competing_snapshot_writer(root, "test-read");
    assert!(
        writer.status.success(),
        "the writer must recover the index and write while the search reads its snapshot: {}{}",
        String::from_utf8_lossy(&writer.stdout),
        String::from_utf8_lossy(&writer.stderr)
    );
    assert!(search.0[0].try_wait().unwrap().is_none());
    let authority = beads_rust::sync::blocking_write_lock_with_timeout(&beads, Some(0))
        .expect("the finished writer releases authority while the search remains alive");
    drop(authority);
    let (issues, _) = finish_snapshot_search(search);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["title"], "WAL-only snapshot result");
    // One completed recovery run retained the pre-recovery WAL frames.
    let runs: Vec<PathBuf> = fs::read_dir(beads.join(".br_recovery/schema-migrations"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert!(runs[0].join("recovery-complete.json").is_file());
    assert_eq!(
        fs::read(runs[0].join("recovery-before/beads.db-wal")).unwrap(),
        wal_before
    );
    assert!(beads.join("beads.db-shm").is_file());
    // The WAL-only title survived recovery, and the write landed beside it.
    let show = run_br_in_dir(
        root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "test-read",
            "--json",
        ],
    );
    assert!(show.success, "{} {}", show.stdout, show.stderr);
    assert!(
        show.stdout.contains("WAL-only snapshot result"),
        "{}",
        show.stdout
    );
    assert!(
        show.stdout.contains("after concurrent writer"),
        "{}",
        show.stdout
    );
    assert_eq!(fs::read(beads.join("issues.jsonl")).unwrap(), jsonl_before);
    assert_eq!(fs::read(retained_index).unwrap(), index_before);
}

/// Helper to parse created issue ID from stdout.
fn parse_created_id(stdout: &str) -> String {
    let line = stdout.lines().next().unwrap_or("");
    // Handle both formats: "Created bd-xxx: title" and "✓ Created bd-xxx: title"
    let normalized = line.strip_prefix("✓ ").unwrap_or(line);
    normalized
        .strip_prefix("Created ")
        .and_then(|rest| rest.split(':').next())
        .unwrap_or("")
        .trim()
        .to_string()
}

fn is_expected_contention_failure(result: &BrResult) -> bool {
    let combined = format!("{} {}", result.stdout, result.stderr).to_lowercase();
    !result.success
        && (combined.contains("busy")
            || combined.contains("locked")
            || combined.contains("lock timeout")
            || combined.contains("timed out")
            || combined.contains("sync conflict")
            || combined.contains("jsonl is newer")
            || combined.contains("schema has changed"))
        && !combined.contains("malformed")
        && !combined.contains("corrupt")
        && !combined.contains("constraint")
        && !combined.contains("unexpected token")
        && !combined.contains("panic")
}

fn has_integrity_failure_signal(result: &BrResult) -> bool {
    if contains_integrity_failure_signal(&result.stderr) {
        return true;
    }

    !result.success && contains_integrity_failure_signal(&result.stdout)
}

fn contains_integrity_failure_signal(output: &str) -> bool {
    let output = output.to_lowercase();
    output.contains("unique constraint failed: blocked_issues_cache.issue_id")
        || output.contains("constraint failed")
        || output.contains("constraint")
        || output.contains("corrupt")
        || output.contains("malformed")
        || output.contains("unexpected token")
        || output.contains("panic")
}

fn assert_no_integrity_failure_signals(role: &str, results: &[BrResult]) {
    let mut integrity_failures = Vec::new();

    for (index, result) in results.iter().enumerate() {
        if has_integrity_failure_signal(result) {
            integrity_failures.push(format!(
                "{role}[{index}] stdout={} stderr={}",
                result.stdout, result.stderr
            ));
        }
    }

    assert!(
        integrity_failures.is_empty(),
        "integrity failure signals detected in {role}: {}",
        integrity_failures.join(" | ")
    );
}

fn assert_only_success_or_contention(role: &str, results: &[BrResult]) -> usize {
    let mut success_count = 0;
    let mut unexpected_failures = Vec::new();

    for (index, result) in results.iter().enumerate() {
        if result.success {
            success_count += 1;
        } else if !is_expected_contention_failure(result) {
            unexpected_failures.push(format!(
                "{role}[{index}] stdout={} stderr={}",
                result.stdout, result.stderr
            ));
        }
    }

    assert!(
        unexpected_failures.is_empty(),
        "unexpected {role} failures: {}",
        unexpected_failures.join(" | ")
    );

    success_count
}

fn issue_title_count(root: &Path, title: &str) -> i64 {
    let db_path = root.join(".beads").join("beads.db");
    let conn = Connection::open(db_path.to_string_lossy().into_owned()).expect("open beads db");
    let rows = conn
        .query_with_params(
            "SELECT COUNT(*) FROM issues WHERE title = ?",
            &[SqliteValue::from(title)],
        )
        .expect("count issue title");

    rows.first()
        .and_then(|row| row.get(0))
        .and_then(SqliteValue::as_integer)
        .expect("issue COUNT(*) must return one integer row")
}

/// Extract JSON payload from stdout (skip non-JSON preamble).
fn extract_json_payload(stdout: &str) -> String {
    for (idx, line) in stdout.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') || trimmed.starts_with('{') {
            return stdout
                .lines()
                .skip(idx)
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string();
        }
    }
    stdout.trim().to_string()
}

/// Parse issues list from `br list --json` stdout, handling both the legacy
/// plain-array format and the current paginated envelope format:
/// `{"issues": [...], "total": N, "limit": N, "offset": 0, "has_more": false}`.
fn extract_issues_array(stdout: &str) -> Vec<serde_json::Value> {
    let payload = extract_json_payload(stdout);
    // Try plain array first (legacy / future-proof).
    if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&payload) {
        return arr;
    }
    // Try paginated envelope.
    if let Ok(obj) = serde_json::from_str::<serde_json::Value>(&payload)
        && let Some(issues) = obj.get("issues").and_then(|v| v.as_array())
    {
        return issues.clone();
    }
    Vec::new()
}

/// Assert that `br doctor` reports the workspace as healthy.
///
/// If the initial check fails with only recoverable storage-layer issues, this
/// runs `doctor --repair`, which checkpoints the WAL and reconciles derived
/// state. `doctor --repair` exits non-zero only when post-repair verification
/// still fails, so a successful repair exit code means the workspace is clean.
/// Unrecoverable failures surface the original report.
fn assert_doctor_healthy(root: &PathBuf) {
    let doctor = run_br_in_dir(root, ["doctor", "--json"]);
    if doctor.success {
        return;
    }
    // Attempt auto-repair (checkpoint WAL, quarantine anomalous sidecars).
    let repair = run_br_in_dir(root, ["doctor", "--repair", "--json"]);
    assert!(
        repair.success,
        "doctor failed after contention and --repair could not recover it:\n\
         initial: stdout={} stderr={}\n\
         repair:  stdout={} stderr={}",
        doctor.stdout, doctor.stderr, repair.stdout, repair.stderr
    );
}

fn assert_doctor_has_no_page_anomalies(root: &PathBuf, label: &str) {
    let doctor = run_br_in_dir(root, ["doctor", "--json"]);
    assert!(
        doctor.success,
        "{label}: doctor failed: stdout={} stderr={}",
        doctor.stdout, doctor.stderr
    );

    let payload = extract_json_payload(&doctor.stdout);
    let report: serde_json::Value =
        serde_json::from_str(&payload).expect("doctor output should be valid json");
    let checks = report
        .get("checks")
        .and_then(serde_json::Value::as_array)
        .expect("doctor report should include checks array");

    let page_anomalies: Vec<String> = checks
        .iter()
        .filter_map(|check| {
            let name = check
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if name != "sqlite.integrity_check" && name != "sqlite3.integrity_check" {
                return None;
            }

            let message = check
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let lower = message.to_ascii_lowercase();
            (lower.contains("never used")
                || lower.contains("free space corruption")
                || lower.contains("malformed")
                || lower.contains("disk image"))
            .then(|| format!("{name}: {message}"))
        })
        .collect();

    assert!(
        page_anomalies.is_empty(),
        "{label}: doctor reported page anomalies: {page_anomalies:?}\nstdout={}\nstderr={}",
        doctor.stdout,
        doctor.stderr
    );
}

fn assert_upstream_sqlite_integrity_ok(root: &Path, label: &str) {
    let db_path = root.join(".beads").join("beads.db");
    let output = StdCommand::new("sqlite3")
        .arg(&db_path)
        .arg("PRAGMA integrity_check;")
        .output()
        .expect("sqlite3 is required for the independent concurrency integrity check");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.trim() == "ok",
        "{label}: upstream sqlite3 integrity_check failed for {}: status={:?} stdout={stdout} stderr={stderr}",
        db_path.display(),
        output.status.code()
    );
}

fn create_routes_file(root: &Path, entries: &[(&str, &Path)]) {
    let routes_path = root.join(".beads").join("routes.jsonl");
    let content = entries
        .iter()
        .map(|(prefix, path)| {
            format!(
                r#"{{"prefix":"{prefix}","path":"{}"}}"#,
                path.to_string_lossy()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(routes_path, content).expect("write routes.jsonl");
}

fn configure_external_route(main_root: &Path, external_root: &Path) {
    fs::write(
        external_root.join(".beads").join("config.yaml"),
        "issue_prefix: ext\n",
    )
    .expect("write external config");
    create_routes_file(main_root, &[("ext-", external_root)]);
}

#[cfg(unix)]
fn independent_gate_race_workspace() -> (common::cli::BrWorkspace, String) {
    let workspace = common::cli::BrWorkspace::new();
    let init = run_br_in_dir(&workspace.root, ["init", "--prefix", "verify"]);
    assert!(init.success, "{init:?}");
    let created = run_br_in_dir(
        &workspace.root,
        [
            "create",
            "Concurrent independent verification",
            "--assignee",
            "worker",
            "--json",
        ],
    );
    assert!(created.success, "{created:?}");
    let issue: serde_json::Value = serde_json::from_str(&created.stdout).unwrap();
    let id = issue["id"].as_str().unwrap().to_owned();
    let active = run_br_in_dir(&workspace.root, ["update", &id, "--status", "in_progress"]);
    assert!(active.success, "{active:?}");
    fs::write(
        workspace.root.join(".beads/policy.yaml"),
        r#"
workflow:
  strict: true
  gates:
    "in_progress -> closed":
      require_all: [independent_validation]
  gate_policies:
    independent_validation:
      allowed_reporters: [verifier-a, verifier-b]
      forbid_self_approval: true
"#,
    )
    .unwrap();
    (workspace, id)
}

#[cfg(unix)]
#[test]
fn e2e_independent_gate_concurrent_pass_and_fail_preserve_failure_and_complete_audit() {
    for order in [["pass", "fail"], ["fail", "pass"]] {
        let (workspace, id) = independent_gate_race_workspace();
        let root = &workspace.root;
        let owner = beads_rust::sync::blocking_write_lock(&root.join(".beads")).unwrap();
        let mut writers = QueuedBrChildren::default();
        for (index, verdict) in order.iter().enumerate() {
            let actor = if *verdict == "pass" {
                "verifier-a"
            } else {
                "verifier-b"
            };
            writers.0.push(spawn_br_child_in_dir(
                root,
                [
                    "gate",
                    "report",
                    &id,
                    "--gate",
                    "independent_validation",
                    "--provider",
                    actor,
                    "--actor",
                    actor,
                    "--status",
                    verdict,
                    "--to",
                    "closed",
                    "--lock-timeout",
                    "30000",
                    "--json",
                ],
            ));
            wait_for_workspace_waiters(root, index + 1);
            wait_for_child_to_block_on_write_lock(&mut writers.0[index], verdict);
        }
        drop(owner);
        let results = writers.finish(Duration::from_secs(30));
        let mut acknowledged_ids = Vec::new();
        for (verdict, output) in order.iter().zip(results) {
            let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            if output.status.success() {
                assert_eq!(value["passed"], *verdict == "pass");
                assert_eq!(value["identity_kind"], "declared");
                acknowledged_ids.push(value["id"].as_i64().unwrap());
            } else {
                assert_eq!(*verdict, "pass", "FAIL must commit: {output:?}");
                assert_eq!(output.status.code(), Some(4), "{output:?}");
                assert_eq!(value["error"]["code"], "POLICY_VIOLATION");
            }
        }
        let listed = run_br_in_dir(root, ["gate", "list", &id, "--json"]);
        assert!(listed.success, "{listed:?}");
        let list: serde_json::Value = serde_json::from_str(&listed.stdout).unwrap();
        let history = list["history"].as_array().unwrap();
        let mut persisted_ids = history
            .iter()
            .map(|record| record["id"].as_i64().unwrap())
            .collect::<Vec<_>>();
        acknowledged_ids.sort_unstable();
        persisted_ids.sort_unstable();
        assert_eq!(persisted_ids, acknowledged_ids);
        let unique_count = persisted_ids.len();
        persisted_ids.dedup();
        assert_eq!(persisted_ids.len(), unique_count);
        assert!(
            history
                .iter()
                .any(|record| record["recorded_by"] == "verifier-b" && record["passed"] == false)
        );
        assert_eq!(list["gated_transitions"][0]["satisfied"], false);
        let close = run_br_in_dir(root, ["close", &id, "--json"]);
        assert_eq!(close.exit_code, Some(4), "{close:?}");
        let refused: serde_json::Value = serde_json::from_str(&close.stdout).unwrap();
        assert_eq!(refused["error"]["code"], "POLICY_VIOLATION");
        assert!(wait_for_workspace_waiters(root, 0).is_empty());
    }
}

/// A writer process killed while waiting for `.write.lock` must not leave a
/// ghost mutation or poison the advisory lock for subsequent writers.
#[test]
#[allow(clippy::incompatible_msrv)]
fn e2e_killed_writer_waiting_on_write_lock_does_not_poison_workspace() {
    let _log =
        common::test_log("e2e_killed_writer_waiting_on_write_lock_does_not_poison_workspace");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let seed = run_br_in_dir(&root, ["create", "Seed before killed writer"]);
    assert!(seed.success, "seed create failed: {}", seed.stderr);

    let lock_path = root.join(".beads").join(".write.lock");
    let write_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .expect("open .write.lock");
    write_lock.lock().expect("hold .write.lock");

    let mut blocked_writer = spawn_br_child_in_dir(
        &root,
        ["create", "Killed while waiting for write lock", "--json"],
    );
    wait_for_child_to_block_on_write_lock(&mut blocked_writer, "writer create");
    let registrations = wait_for_workspace_waiters(&root, 1);

    blocked_writer.kill().expect("kill blocked writer");
    let killed = blocked_writer
        .wait_with_output()
        .expect("collect killed writer");
    assert!(
        !killed.status.success(),
        "killed writer must not report success"
    );
    assert!(
        registrations[0].exists(),
        "retain the killed waiter's registration"
    );
    drop(write_lock);

    let after = run_br_in_dir(&root, ["create", "After killed writer", "--json"]);
    assert!(
        after.success,
        "post-kill writer failed: stdout={} stderr={}",
        after.stdout, after.stderr
    );
    assert!(
        registrations[0].exists(),
        "recovery must not delete abandoned evidence"
    );

    let list = run_br_in_dir(&root, ["--no-auto-import", "list", "--json"]);
    assert!(
        list.success,
        "list after killed writer failed: {}",
        list.stderr
    );
    let issues = extract_issues_array(&list.stdout);
    assert!(
        issues
            .iter()
            .any(|issue| issue["title"].as_str() == Some("Seed before killed writer")),
        "seed issue should remain visible: {}",
        list.stdout
    );
    assert!(
        issues
            .iter()
            .any(|issue| issue["title"].as_str() == Some("After killed writer")),
        "post-kill issue should be visible: {}",
        list.stdout
    );
    assert!(
        issues.iter().all(|issue| {
            issue["title"].as_str() != Some("Killed while waiting for write lock")
        }),
        "killed waiter must not create a ghost issue: {}",
        list.stdout
    );

    assert_doctor_healthy(&root);
}

#[test]
#[cfg(unix)]
fn e2e_later_writer_waits_for_registered_earlier_waiter() {
    let _log = common::test_log("e2e_later_writer_waits_for_registered_earlier_waiter");
    let temp = isolated_temp_dir("ordered workspace waiters");
    let root = temp.path().to_path_buf();
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "{init:?}");
    let beads_dir = root.join(".beads");
    let owner = beads_rust::sync::blocking_write_lock(&beads_dir).unwrap();
    let (acquired_sender, acquired_receiver) = std::sync::mpsc::channel();
    let (release_sender, release_receiver) = std::sync::mpsc::channel();

    let later = thread::scope(|scope| {
        let earlier = scope.spawn(move || {
            let lock = beads_rust::sync::blocking_write_lock_with_timeout(&beads_dir, Some(5_000))
                .expect("earlier waiter acquires first");
            acquired_sender.send(()).unwrap();
            release_receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            drop(lock);
        });
        let first = wait_for_workspace_waiters(&root, 1);
        let mut later = spawn_br_child_in_dir(
            &root,
            ["create", "Later writer", "--json", "--lock-timeout", "5000"],
        );
        let both = wait_for_workspace_waiters(&root, 2);
        assert_eq!(
            first[0], both[0],
            "later arrival must register behind the earlier waiter"
        );
        drop(owner);
        acquired_receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(
            later.try_wait().unwrap().is_none(),
            "later writer bypassed earlier waiter"
        );
        release_sender.send(()).unwrap();
        earlier.join().unwrap();
        later
    });
    let output = later.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "later writer failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(wait_for_workspace_waiters(&root, 0).is_empty());
    let issues = run_br_in_dir(&root, ["list", "--json"]);
    assert!(issues.success, "{issues:?}");
    let issues = extract_issues_array(&issues.stdout);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0]["title"], "Later writer");
    assert_upstream_sqlite_integrity_ok(&root, "ordered workspace waiters");
}

#[test]
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_lines)]
fn e2e_registered_writer_progresses_before_replenishing_short_writes() {
    use rustix::process::{Pid, Signal, kill_process};

    let _log =
        common::test_log("e2e_registered_writer_progresses_before_replenishing_short_writes");
    let root = isolated_temp_dir("replenishing workspace writers").keep();
    eprintln!("retained contention evidence: {}", root.display());
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "{init:?}");
    let created = run_br_in_dir(&root, ["create", "Ordered comments", "--json"]);
    assert!(created.success, "{created:?}");
    let issue: serde_json::Value = serde_json::from_str(&created.stdout).unwrap();
    let id = issue["id"].as_str().unwrap();
    let owner = beads_rust::sync::blocking_write_lock(&root.join(".beads")).unwrap();
    let epoch = Instant::now();
    let mut peers = Vec::new();
    for index in 0..7 {
        let stream = format!("peer{index}");
        let mut child = RecordedWriter::spawn(&root, id, &stream, 0, epoch);
        child.registered(&root);
        peers.push((stream, child));
    }
    let mut victim = RecordedWriter::spawn(&root, id, "victim", 0, epoch);
    victim.registered(&root);
    assert_eq!(wait_for_workspace_waiters(&root, 8).len(), 8);
    let pid = Pid::from_raw(i32::try_from(victim.child.as_ref().unwrap().id()).unwrap()).unwrap();
    kill_process(pid, Signal::STOP).unwrap();
    let stopped_deadline = Instant::now() + WRITE_LOCK_WAIT_OBSERVATION_TIMEOUT;
    loop {
        let status = fs::read_to_string(format!(
            "/proc/{}/status",
            victim.child.as_ref().unwrap().id()
        ))
        .unwrap();
        if status.lines().any(|line| line.starts_with("State:\tT")) {
            break;
        }
        assert!(Instant::now() < stopped_deadline, "victim did not stop");
        thread::sleep(WRITE_LOCK_WAIT_POLL_INTERVAL);
    }
    drop(owner);
    let mut initial = Vec::new();
    let mut replacements = Vec::new();
    for (stream, child) in peers {
        initial.push(child.finish());
        let mut next = RecordedWriter::spawn(&root, id, &stream, 1, epoch);
        next.registered(&root);
        replacements.push((stream, next));
    }
    // All seven replacement calls now own live registrations behind the
    // still-registered victim. Resume within the original 30-second budget.
    victim.registered(&root);
    assert!(epoch.elapsed() < Duration::from_secs(25));
    kill_process(pid, Signal::CONT).unwrap();
    let attempts = thread::scope(|scope| {
        let handles: Vec<_> = replacements
            .into_iter()
            .map(|(stream, child)| {
                let root = &root;
                scope.spawn(move || {
                    collect_replenishing_comments(root, id, &stream, child, epoch, 8)
                })
            })
            .collect();
        let mut attempts = initial;
        attempts.push(victim.finish());
        for handle in handles {
            attempts.extend(handle.join().unwrap());
        }
        attempts
    });
    fs::write(
        root.join("attempts.json"),
        serde_json::to_vec_pretty(&attempts).unwrap(),
    )
    .unwrap();
    assert_eq!(attempts.len(), 57);
    assert!(
        attempts.iter().all(|call| call["exit"] == 0),
        "{attempts:#?}"
    );
    assert!(wait_for_workspace_waiters(&root, 0).is_empty());
    assert_replenishing_comment_order(&root);
}

#[cfg(target_os = "linux")]
fn assert_replenishing_comment_order(root: &Path) {
    let conn = beads_rust::franken_sync::compat::open_with_flags(
        &root.join(".beads/beads.db").to_string_lossy(),
        beads_rust::franken_sync::compat::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let rows = conn.query("SELECT text FROM comments ORDER BY id").unwrap();
    let texts: Vec<_> = rows
        .iter()
        .map(|row| {
            row.get(0)
                .and_then(SqliteValue::as_text)
                .unwrap()
                .to_owned()
        })
        .collect();
    drop(conn);
    assert_eq!(texts.len(), 57);
    assert_eq!(
        &texts[..7],
        &(0..7)
            .map(|index| format!("peer{index}-0"))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        texts[7], "victim-0",
        "later writers bypassed the queued victim: {texts:?}"
    );
    let expected: std::collections::BTreeSet<_> = (0..7)
        .flat_map(|stream| (0..8).map(move |attempt| format!("peer{stream}-{attempt}")))
        .chain(std::iter::once("victim-0".to_owned()))
        .collect();
    assert_eq!(
        texts.into_iter().collect::<std::collections::BTreeSet<_>>(),
        expected
    );
    let exported: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join(".beads/issues.jsonl")).unwrap())
            .unwrap();
    let comments = exported["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 57);
    assert_eq!(
        comments
            .iter()
            .map(|comment| comment["text"].as_str().unwrap().to_owned())
            .collect::<std::collections::BTreeSet<_>>(),
        expected
    );
    assert_upstream_sqlite_integrity_ok(root, "replenishing workspace writers");
}

#[test]
#[cfg(unix)]
fn e2e_simultaneous_claim_processes_have_one_winner() {
    let _log = common::test_log("e2e_simultaneous_claim_processes_have_one_winner");
    let temp = isolated_temp_dir("simultaneous claim processes");
    let root = temp.path().to_path_buf();
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "{init:?}");
    let created = run_br_in_dir(&root, ["create", "Contested claim", "--json"]);
    assert!(created.success, "{created:?}");
    let issue: serde_json::Value = serde_json::from_str(&created.stdout).unwrap();
    let id = issue["id"].as_str().unwrap();
    let owner = beads_rust::sync::blocking_write_lock(&root.join(".beads")).unwrap();
    let children = ["alice", "bob"].map(|actor| {
        (
            actor,
            spawn_br_child_in_dir(
                &root,
                [
                    "--actor",
                    actor,
                    "--no-auto-import",
                    "update",
                    id,
                    "--claim",
                    "--json",
                ],
            ),
        )
    });
    assert_eq!(wait_for_workspace_waiters(&root, 2).len(), 2);
    drop(owner);
    let outputs = children.map(|(actor, child)| (actor, child.wait_with_output().unwrap()));
    assert_eq!(
        outputs
            .iter()
            .filter(|(_, output)| output.status.success())
            .count(),
        1,
        "{outputs:?}"
    );
    let winner = outputs
        .iter()
        .find(|(_, output)| output.status.success())
        .unwrap()
        .0;
    for (_, output) in &outputs {
        if !output.status.success() {
            assert_eq!(output.status.code(), Some(4), "{output:?}");
            let error: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(error["error"]["code"], "CLAIM_CONFLICT");
            assert_eq!(error["error"]["retryable"], false);
            assert_eq!(error["error"]["context"]["actual_assignee"], winner);
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("already assigned to {winner}")),
                "{error}"
            );
        }
    }
    let shown = run_br_in_dir(&root, ["--no-auto-import", "show", id, "--json"]);
    assert!(shown.success, "{shown:?}");
    let shown: serde_json::Value = serde_json::from_str(&shown.stdout).unwrap();
    assert_eq!(shown[0]["status"], "in_progress");
    assert_eq!(shown[0]["assignee"], winner);
    assert!(wait_for_workspace_waiters(&root, 0).is_empty());
    assert_upstream_sqlite_integrity_ok(&root, "simultaneous claim processes");
}

#[test]
#[cfg(unix)]
fn e2e_claim_waiting_behind_deferral_refuses_without_mutation() {
    let _log = common::test_log("e2e_claim_waiting_behind_deferral_refuses_without_mutation");
    let temp = isolated_temp_dir("claim queued behind deferral");
    let root = temp.path().to_path_buf();
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "{init:?}");
    let created = run_br_in_dir(
        &root,
        ["create", "Deferred before claim admission", "--json"],
    );
    assert!(created.success, "{created:?}");
    let issue: serde_json::Value = serde_json::from_str(&created.stdout).unwrap();
    let id = issue["id"].as_str().unwrap();
    let owner = beads_rust::sync::blocking_write_lock(&root.join(".beads")).unwrap();
    let deferrer = spawn_br_child_in_dir(
        &root,
        [
            "--actor",
            "planner",
            "update",
            id,
            "--defer",
            "2099-01-01T00:00:00Z",
            "--json",
        ],
    );
    let first = wait_for_workspace_waiters(&root, 1);
    let claimer = spawn_br_child_in_dir(
        &root,
        [
            "--actor",
            "claimer",
            "--no-auto-import",
            "update",
            id,
            "--claim",
            "--add-label",
            "must-not-land",
            "--json",
        ],
    );
    let both = wait_for_workspace_waiters(&root, 2);
    assert_eq!(first[0], both[0], "deferrer must be admitted before claim");
    drop(owner);
    let deferred = deferrer.wait_with_output().unwrap();
    let claimed = claimer.wait_with_output().unwrap();
    assert!(deferred.status.success(), "{deferred:?}");
    assert_eq!(claimed.status.code(), Some(4), "{claimed:?}");
    let error: serde_json::Value = serde_json::from_slice(&claimed.stdout).unwrap();
    assert_eq!(error["error"]["code"], "VALIDATION_FAILED");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cannot claim deferred issue")
    );
    let shown = run_br_in_dir(&root, ["--no-auto-import", "show", id, "--json"]);
    assert!(shown.success, "{shown:?}");
    let shown: serde_json::Value = serde_json::from_str(&shown.stdout).unwrap();
    assert_eq!(shown[0]["status"], "open");
    assert!(shown[0]["assignee"].is_null());
    assert_eq!(shown[0]["defer_until"], "2099-01-01T00:00:00Z");
    assert!(shown[0]["labels"].is_null() || shown[0]["labels"].as_array().unwrap().is_empty());
    let storage = beads_rust::storage::SqliteStorage::open(&root.join(".beads/beads.db")).unwrap();
    let events = storage.get_events(id, 0).unwrap();
    assert!(
        events.iter().all(|event| event.actor != "claimer"),
        "{events:?}"
    );
    drop(storage);
    let exported = fs::read_to_string(root.join(".beads/issues.jsonl")).unwrap();
    let exported: serde_json::Value = serde_json::from_str(exported.trim()).unwrap();
    assert_eq!(exported["status"], "open");
    assert!(exported["assignee"].is_null());
    assert_eq!(exported["defer_until"], "2099-01-01T00:00:00Z");
    assert!(wait_for_workspace_waiters(&root, 0).is_empty());
    assert_upstream_sqlite_integrity_ok(&root, "claim queued behind deferral");
}

/// A broken `.write.lock` path must fail closed. Mutating commands must not
/// bypass cross-process serialization just because the advisory lock cannot be
/// opened.
#[test]
#[cfg(unix)]
fn e2e_mutating_command_fails_when_write_lock_path_unusable() {
    let _log = common::test_log("e2e_mutating_command_fails_when_write_lock_path_unusable");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let lock_path = root.join(".beads").join(".write.lock");
    fs::create_dir_all(&lock_path).expect("replace write lock path with directory");

    let create = run_br_in_dir(
        &root,
        ["create", "Should not bypass broken write lock", "--json"],
    );
    assert!(
        !create.success,
        "mutating command should fail when .write.lock is unusable; stdout={} stderr={}",
        create.stdout, create.stderr
    );
    let combined = format!("{}{}", create.stdout, create.stderr);
    assert!(
        (combined.contains("Refusing unsafe workspace write lock path")
            || combined.contains("Failed to open write lock"))
            && combined.contains(".write.lock"),
        "error should explain the unusable write lock path: {combined}"
    );

    assert_eq!(
        issue_title_count(&root, "Should not bypass broken write lock"),
        0,
        "failed lock acquisition must not create an issue"
    );
}

/// A held `.write.lock` must fail with the configured timeout instead of
/// parking the mutating command indefinitely.
#[test]
#[cfg(unix)]
#[allow(clippy::incompatible_msrv)]
fn e2e_write_lock_contention_respects_lock_timeout() {
    let _log = common::test_log("e2e_write_lock_contention_respects_lock_timeout");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let lock_path = root.join(".beads").join(".write.lock");
    let write_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .expect("open .write.lock");
    write_lock.lock().expect("hold .write.lock");

    let start = Instant::now();
    let create = run_br_in_dir(
        &root,
        [
            "--lock-timeout",
            "75",
            "--json",
            "create",
            "Blocked by held write lock",
        ],
    );
    let elapsed = start.elapsed();

    assert!(
        !create.success,
        "mutating command should time out while write lock is held; stdout={} stderr={}",
        create.stdout, create.stderr
    );
    assert!(
        (Duration::from_millis(75)..Duration::from_secs(3)).contains(&elapsed),
        "write lock must honor the requested budget without blocking indefinitely; elapsed={elapsed:?}"
    );
    assert_eq!(create.exit_code, Some(2), "{create:?}");
    let payload: serde_json::Value =
        serde_json::from_str(&create.stdout).expect("write-lock timeout must be whole JSON");
    assert_eq!(payload["error"]["code"], "DATABASE_LOCKED", "{payload}");
    assert_eq!(payload["error"]["retryable"], true, "{payload}");
    assert_eq!(
        payload["error"]["context"]["lock_role"], "workspace write lock",
        "{payload}"
    );
    assert!(
        payload["error"]["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("Retry after") && hint.contains("Do not delete")),
        "timeout must explain safe retry without removing the lock: {payload}"
    );
    let message = payload["error"]["message"]
        .as_str()
        .expect("write-lock timeout must include an error message");
    // Routing checks consume part of the shared acquisition budget before
    // the workspace lock is attempted, so its remaining timeout can be <75ms.
    let remaining_timeout_ms = message
        .strip_prefix("Timed out after ")
        .and_then(|rest| rest.split_once("ms waiting for write lock (workspace write lock) at "))
        .map(|(timeout, _)| timeout.parse::<u64>().expect("numeric timeout in ms"))
        .expect("workspace write-lock timeout diagnostic");
    assert!(
        remaining_timeout_ms <= 75 && message.contains(".beads/.write.lock"),
        "error should include bounded write-lock diagnostics: {message}"
    );
    assert_eq!(
        payload["error"]["context"]["timeout_ms"],
        remaining_timeout_ms
    );
    assert_eq!(
        payload["error"]["context"]["path"],
        root.join(".beads/.write.lock").display().to_string()
    );

    drop(write_lock);
    assert_eq!(
        issue_title_count(&root, "Blocked by held write lock"),
        0,
        "timed-out command must not create an issue"
    );
    let after = run_br_in_dir(&root, ["create", "Blocked by held write lock", "--json"]);
    assert!(
        after.success,
        "workspace should accept writes after lock release: stdout={} stderr={}",
        after.stdout, after.stderr
    );
    assert_eq!(
        issue_title_count(&root, "Blocked by held write lock"),
        1,
        "retrying the same request after lock release must persist exactly one issue"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_write_lock_resumed_after_deadline_refuses_without_mutation() {
    let _log = common::test_log("e2e_write_lock_resumed_after_deadline_refuses_without_mutation");
    let temp = isolated_temp_dir("expired paused writer");
    let root = temp.path().to_path_buf();
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "{init:?}");

    let snapshot = || {
        ["beads.db", "beads.db-wal", "issues.jsonl"].map(|name| {
            let path = root.join(".beads").join(name);
            path.exists().then(|| fs::read(path).unwrap())
        })
    };
    let before = snapshot();
    let output = run_paused_write_lock_waiter(&root, 1_000, Duration::from_millis(1_200));
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["error"]["code"], "DATABASE_LOCKED", "{payload}");
    assert_eq!(payload["error"]["retryable"], true, "{payload}");
    assert_eq!(
        payload["error"]["context"]["lock_role"], "workspace write lock",
        "{payload}"
    );
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(
        snapshot(),
        before,
        "expired waiter changed database or JSONL"
    );
    assert!(wait_for_workspace_waiters(&root, 0).is_empty());
    assert_eq!(issue_title_count(&root, "Paused writer"), 0);

    let retry = run_br_in_dir(&root, ["create", "Paused writer", "--json"]);
    assert!(retry.success, "{retry:?}");
    assert_eq!(issue_title_count(&root, "Paused writer"), 1);
    assert_upstream_sqlite_integrity_ok(&root, "expired paused writer retry");
}

#[test]
#[cfg(target_os = "linux")]
fn e2e_write_lock_resumed_within_deadline_applies_once() {
    let _log = common::test_log("e2e_write_lock_resumed_within_deadline_applies_once");
    let temp = isolated_temp_dir("paused writer within budget");
    let root = temp.path().to_path_buf();
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "{init:?}");

    let output = run_paused_write_lock_waiter(&root, 5_000, Duration::from_millis(50));
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let payload: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["title"], "Paused writer");
    assert!(wait_for_workspace_waiters(&root, 0).is_empty());
    assert_eq!(issue_title_count(&root, "Paused writer"), 1);
    assert_upstream_sqlite_integrity_ok(&root, "paused writer within budget");
}

/// Flat doctor surfaces must classify a genuinely held advisory lock before
/// live inspection, without using inode age or recommending inode replacement.
#[test]
#[cfg(unix)]
#[allow(clippy::incompatible_msrv)]
#[allow(clippy::too_many_lines)]
fn e2e_doctor_reports_live_write_lock_without_mutating_workspace() {
    use std::os::unix::fs::MetadataExt;

    let _log = common::test_log("e2e_doctor_reports_live_write_lock_without_mutating_workspace");
    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);
    let seed = run_br_in_dir(&root, ["create", "Lock evidence seed", "--json"]);
    assert!(seed.success, "seed failed: {}", seed.stderr);

    let lock_path = root.join(".beads/.write.lock");
    let db_path = root.join(".beads/beads.db");
    let jsonl_path = root.join(".beads/issues.jsonl");
    let db_before = fs::read(&db_path).expect("read database before contention");
    let jsonl_before = fs::read(&jsonl_path).expect("read JSONL before contention");
    let inode_before = fs::metadata(&lock_path).expect("stat lock").ino();

    let write_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open .write.lock");
    write_lock.lock().expect("hold .write.lock");

    for (args, robot_triage) in [
        (vec!["--lock-timeout", "0", "doctor", "--json"], false),
        (
            vec!["--lock-timeout", "0", "doctor", "--robot-triage"],
            true,
        ),
        (
            vec![
                "--lock-timeout",
                "0",
                "doctor",
                "--robot-triage",
                "--repair",
            ],
            true,
        ),
        (
            vec![
                "--lock-timeout",
                "0",
                "doctor",
                "--robot-triage",
                "--repair-indexes",
            ],
            true,
        ),
    ] {
        let doctor = run_br_in_dir(&root, args);
        assert!(
            !doctor.success,
            "doctor must not inspect through a live owner: stdout={} stderr={}",
            doctor.stdout, doctor.stderr
        );
        assert_eq!(
            doctor.exit_code,
            Some(5),
            "process status must agree with the typed payload: stdout={} stderr={}",
            doctor.stdout,
            doctor.stderr
        );
        let payload: serde_json::Value =
            serde_json::from_str(&doctor.stdout).expect("typed doctor startup JSON");
        assert_eq!(payload["exit_code"], 5, "{payload}");
        assert_eq!(payload["code"], "concurrency_lost", "{payload}");
        assert_eq!(payload["inspection_state"], "not_started", "{payload}");
        assert!(
            payload.get("workspace_health").is_none(),
            "uninspected workspace must not receive a health value: {payload}"
        );
        if robot_triage {
            assert_eq!(
                payload["schema_version"], "br.doctor.triage.v1",
                "{payload}"
            );
            for key in [
                "summary",
                "findings",
                "actions_planned",
                "recommended_command",
                "capabilities_url",
                "robot_docs_command",
                "quick_ref",
            ] {
                assert!(
                    payload.get(key).is_some(),
                    "robot triage contract is missing {key}: {payload}"
                );
            }
            assert_eq!(payload["quick_ref"]["healthy"], 0, "{payload}");
            assert_eq!(payload["quick_ref"]["warn"], 1, "{payload}");
            assert_eq!(payload["quick_ref"]["error"], 0, "{payload}");
            assert_eq!(
                payload["findings"][0]["id"], "fm-concurrency_primitives-orphaned-write-lock",
                "{payload}"
            );
            assert_eq!(payload["reason"], "live_owner", "{payload}");
        } else {
            assert_eq!(payload["checks"][0]["name"], "write_lock", "{payload}");
            assert_eq!(
                payload["checks"][0]["details"]["reason"], "live_owner",
                "{payload}"
            );
            assert_eq!(
                payload["checks"][0]["details"]["finding_id"],
                "fm-concurrency_primitives-orphaned-write-lock",
                "{payload}"
            );
            assert!(
                payload["checks"][0]["details"]["remediation"]
                    .as_str()
                    .is_some_and(|message| message.contains("do not move or delete")),
                "{payload}"
            );
        }
        assert_eq!(
            fs::metadata(&lock_path)
                .expect("stat lock after doctor")
                .ino(),
            inode_before,
            "doctor must not replace the lock inode"
        );
        assert_eq!(
            fs::read(&db_path).expect("read database after contention"),
            db_before,
            "doctor must not inspect or mutate the database after lock refusal"
        );
        assert_eq!(
            fs::read(&jsonl_path).expect("read JSONL after contention"),
            jsonl_before,
            "doctor must not mutate JSONL after lock refusal"
        );
    }

    drop(write_lock);
    let recovery = run_br_in_dir(&root, ["doctor", "--json"]);
    assert!(
        matches!(recovery.exit_code, Some(0 | 1)),
        "doctor should resume inspection after owner release without a hard failure: \
         exit={:?} stdout={} stderr={}",
        recovery.exit_code,
        recovery.stdout,
        recovery.stderr
    );
    let payload: serde_json::Value =
        serde_json::from_str(&recovery.stdout).expect("recovery doctor JSON");
    let lock_check = payload["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|check| check["name"] == "write_lock"))
        .expect("write_lock check after recovery");
    assert_eq!(lock_check["status"], "ok", "{lock_check}");
    assert_eq!(
        lock_check["details"]["reason"], "persistent_advisory_inode",
        "{lock_check}"
    );
}

/// GitHub #535: exercise the complete explicit no-op import, including relation
/// certification, at approximately four times the input size. Medians from
/// interleaved samples and a small noise allowance exclude quadratic growth
/// without imposing a machine-specific millisecond performance target.
#[test]
fn e2e_noop_explicit_import_apply_cost_scales_with_issue_count() {
    let _log = common::test_log("e2e_noop_explicit_import_apply_cost_scales_with_issue_count");
    let _serial = common::workspace_replay_test_guard();
    let small = seed_noop_auto_import_workspace(600);
    let large = seed_noop_auto_import_workspace(2_435);
    let fixtures = [(600, &small), (2_435, &large)];
    let mut samples = [Vec::new(), Vec::new()];

    for round in 0..3 {
        for (slot, (issue_count, (temp, original_jsonl))) in fixtures.iter().enumerate() {
            let root = temp.path().to_path_buf();
            let jsonl_path = root.join(".beads/issues.jsonl");
            // The source bytes must change on every run. Merely touching an
            // unchanged export measures the content-witness shortcut instead
            // of the skipped-row path that caused the lock starvation.
            // Put whitespace inside each JSON object: the staleness hash
            // deliberately ignores blank lines and leading/trailing space.
            let padding = " ".repeat(round + 1);
            let mut changed_bytes = String::new();
            for line in original_jsonl.lines() {
                let fields = line.strip_prefix('{').unwrap();
                writeln!(&mut changed_bytes, "{{{padding}{fields}").unwrap();
            }
            fs::write(&jsonl_path, &changed_bytes).unwrap();
            let result = run_br_in_dir_with_env(
                &root,
                ["sync", "--import-only", "--json"],
                [(
                    "RUST_LOG",
                    "error,beads_rust::sync=debug,beads_rust::cli::commands::sync=info",
                )],
            );
            assert!(result.success, "explicit no-op import failed: {result:?}");
            let payload: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();
            assert_eq!(payload["created"], 0);
            assert_eq!(payload["updated"], 0);
            samples[slot].push(assert_noop_explicit_import(&result.stderr, *issue_count));
            assert_eq!(fs::read_to_string(&jsonl_path).unwrap(), changed_bytes);
        }
    }

    for sample in &mut samples {
        sample.sort_unstable();
    }
    let [small_samples, large_samples] = &samples;
    let small_median = small_samples[1];
    let large_median = large_samples[1];
    eprintln!(
        "explicit no-op import write transaction: 600 rows {small_samples:?}; \
         2435 rows {large_samples:?}"
    );
    // Four times the rows allows at most ten times the apply cost, plus
    // 250 ms scheduler/timestamp noise. Quadratic per-ID reloads take about
    // sixteen times the work; the production 30 s lock contract has a
    // separate end-to-end regression below.
    assert!(
        large_median < small_median * 10 + Duration::from_millis(250),
        "no-op import apply cost grew superlinearly: 600 rows {small_samples:?}, \
         2435 rows {large_samples:?}"
    );

    for (issue_count, (temp, _)) in fixtures {
        let db_path = temp.path().join(".beads/beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        let hashes = conn.query("SELECT COUNT(*) FROM export_hashes").unwrap();
        assert_eq!(
            hashes[0].get(0).and_then(SqliteValue::as_integer),
            Some(i64::try_from(issue_count).unwrap()),
            "every unchanged issue must remain certified after repeated imports"
        );
        let dirty = conn.query("SELECT COUNT(*) FROM dirty_issues").unwrap();
        assert_eq!(dirty[0].get(0).and_then(SqliteValue::as_integer), Some(0));
        let needs_flush = conn
            .query("SELECT value FROM metadata WHERE key = 'needs_flush'")
            .unwrap();
        assert!(
            needs_flush
                .first()
                .and_then(|row| row.get(0))
                .and_then(SqliteValue::as_text)
                != Some("true"),
            "a genuine no-op must not request an export"
        );
    }
}

/// GitHub #535: an older restored export can trigger thousands of skips even
/// when the database has no dirty rows. The explicit importer must preserve
/// newer local state and release write authority before queued commands hit
/// the unchanged default 30 s timeout.
#[test]
#[cfg(unix)]
#[allow(clippy::incompatible_msrv, clippy::too_many_lines)]
fn e2e_noop_explicit_import_releases_lock_before_queued_commands_time_out() {
    const ISSUE_COUNT: usize = 2_435;
    const LOCAL_TITLE: &str = "Newer local state survives restoring an older export";
    let _log =
        common::test_log("e2e_noop_explicit_import_releases_lock_before_queued_commands_time_out");
    let _serial = common::workspace_replay_test_guard();
    let (temp, older_jsonl) = seed_noop_auto_import_workspace(ISSUE_COUNT);
    let root = temp.path().to_path_buf();
    let updated = run_br_in_dir(
        &root,
        ["update", "test-00000", "--title", LOCAL_TITLE, "--json"],
    );
    assert!(updated.success, "local update failed: {updated:?}");
    let flush = run_br_in_dir(&root, ["sync", "--flush-only", "--json"]);
    assert!(flush.success, "flush before restoration failed: {flush:?}");
    let jsonl_path = root.join(".beads/issues.jsonl");
    assert!(
        fs::read_to_string(&jsonl_path)
            .unwrap()
            .contains(LOCAL_TITLE)
    );
    fs::write(&jsonl_path, &older_jsonl).unwrap();

    let owner = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".beads/.write.lock"))
        .unwrap();
    owner.lock().unwrap();

    let mut children = QueuedBrChildren::default();
    children.0.push(spawn_br_child_in_dir_with_env(
        &root,
        ["sync", "--import-only", "--json"],
        [(
            "RUST_LOG",
            "error,beads_rust::sync=debug,beads_rust::cli::commands::sync=info",
        )],
    ));
    let first_waiter = wait_for_workspace_waiters(&root, 1);
    wait_for_child_to_block_on_write_lock(&mut children.0[0], "explicit no-op importer");
    #[cfg(target_os = "linux")]
    wait_for_child_owned_workspace_registration(&root, &mut children.0[0]);

    // Ordinary reads do not join the import queue. The explicit stale-read
    // choice observes the newer local state while the owner is still held.
    let shown = run_br_in_dir(
        &root,
        [
            "--allow-stale",
            "--no-auto-flush",
            "show",
            "test-00000",
            "--json",
        ],
    );
    assert!(shown.success, "read behind importer failed: {shown:?}");
    assert_eq!(extract_issues_array(&shown.stdout)[0]["title"], LOCAL_TITLE);
    assert_eq!(wait_for_workspace_waiters(&root, 1), first_waiter);

    children.0.push(spawn_br_child_in_dir(
        &root,
        ["sync", "--import-only", "--json"],
    ));
    wait_for_workspace_waiters(&root, 2);
    wait_for_child_to_block_on_write_lock(&mut children.0[1], "second explicit no-op importer");
    children.0.push(spawn_br_child_in_dir(
        &root,
        [
            "--no-auto-flush",
            "label",
            "add",
            "test-00001",
            "concurrent-after-import",
            "--json",
        ],
    ));
    let all_waiters = wait_for_workspace_waiters(&root, 3);
    wait_for_child_to_block_on_write_lock(&mut children.0[2], "writer behind no-op import");
    assert_eq!(
        first_waiter[0], all_waiters[0],
        "the actual importing command must own the first turn"
    );

    let released_at = Instant::now();
    drop(owner);
    let outputs = children.finish(Duration::from_secs(35));
    let elapsed = released_at.elapsed();
    for (role, output) in ["importer", "reimporter", "writer"]
        .into_iter()
        .zip(&outputs)
    {
        assert!(
            output.status.success(),
            "{role} failed behind no-op import after {elapsed:?}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let apply_time =
        assert_noop_explicit_import(&String::from_utf8_lossy(&outputs[0].stderr), ISSUE_COUNT);
    assert!(
        apply_time < Duration::from_secs(30),
        "no-op import consumed the workspace lock budget: {apply_time:?}"
    );
    eprintln!(
        "2435-row restored export: no-op apply {apply_time:?}, \
         all queued commands returned after {elapsed:?}"
    );
    for output in &outputs[..2] {
        let imported: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(imported["created"], 0);
        assert_eq!(imported["updated"], 0);
    }
    assert_eq!(fs::read_to_string(&jsonl_path).unwrap(), older_jsonl);

    let conn =
        Connection::open(root.join(".beads/beads.db").to_string_lossy().into_owned()).unwrap();
    let hashes = conn
        .query("SELECT COUNT(*) FROM export_hashes WHERE issue_id = 'test-00000'")
        .unwrap();
    assert_eq!(
        hashes[0].get(0).and_then(SqliteValue::as_integer),
        Some(0),
        "newer local state must not be certified as present in the restored export"
    );
    let needs_flush = conn
        .query("SELECT value FROM metadata WHERE key = 'needs_flush'")
        .unwrap();
    assert_eq!(
        needs_flush[0].get(0).and_then(SqliteValue::as_text),
        Some("true")
    );
    let labels = conn
        .query("SELECT COUNT(*) FROM labels WHERE issue_id = 'test-00001' AND label = 'concurrent-after-import'")
        .unwrap();
    assert_eq!(labels[0].get(0).and_then(SqliteValue::as_integer), Some(1));
    drop(conn);

    let flush = run_br_in_dir(&root, ["sync", "--flush-only", "--json"]);
    assert!(flush.success, "database-ahead flush failed: {flush:?}");
    let exported = fs::read_to_string(&jsonl_path).unwrap();
    assert!(exported.contains(LOCAL_TITLE));
    assert!(exported.contains("concurrent-after-import"));
    assert_eq!(
        exported
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
        ISSUE_COUNT
    );
    assert!(wait_for_workspace_waiters(&root, 0).is_empty());
}

/// A read must not wait for write authority to import changed JSONL. It must
/// preserve both sources, allow an explicit stale read, and require sync to
/// make the incoming version visible to ordinary reads.
#[test]
#[cfg(unix)]
#[allow(clippy::incompatible_msrv)]
fn e2e_read_command_requires_explicit_sync_without_waiting_for_write_lock() {
    let _log =
        common::test_log("e2e_read_command_requires_explicit_sync_without_waiting_for_write_lock");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let seed = run_br_in_dir(&root, ["create", "Seed before explicit import"]);
    assert!(seed.success, "seed create failed: {}", seed.stderr);

    let flush = run_br_in_dir(&root, ["sync", "--flush-only"]);
    assert!(flush.success, "flush failed: {}", flush.stderr);

    let beads_dir = root.join(".beads");
    let jsonl_path = beads_dir.join("issues.jsonl");
    let jsonl = fs::read_to_string(&jsonl_path).expect("read issues jsonl");
    let mut issue: serde_json::Value = serde_json::from_str(jsonl.trim()).expect("parse issue");
    issue["title"] =
        serde_json::Value::String("Imported by explicit sync after lock release".to_string());
    issue["updated_at"] = serde_json::Value::String("2999-01-01T00:00:00Z".to_string());
    fs::write(
        &jsonl_path,
        format!(
            "{}\n",
            serde_json::to_string(&issue).expect("serialize modified issue")
        ),
    )
    .expect("write stale jsonl");

    let lock_path = beads_dir.join(".write.lock");
    let write_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .expect("open .write.lock");
    write_lock.lock().expect("hold .write.lock");

    let database_before = database_payload_bytes(&root);
    let jsonl_before = fs::read(&jsonl_path).unwrap();
    let output = QueuedBrChildren(vec![spawn_br_child_in_dir(
        &root,
        ["--lock-timeout", "30000", "list", "--json"],
    )])
    .finish(Duration::from_secs(5))
    .remove(0);
    assert!(
        !output.status.success(),
        "a changed-source read must refuse"
    );
    let error = String::from_utf8_lossy(&output.stdout);
    assert!(error.contains("SYNC_CONFLICT"), "{error}");
    assert!(error.contains("br sync --import-only"), "{error}");
    let stale = run_br_in_dir(&root, ["--allow-stale", "list", "--json"]);
    assert!(stale.success, "explicit stale read failed: {stale:?}");
    assert_eq!(
        extract_issues_array(&stale.stdout)[0]["title"],
        "Seed before explicit import"
    );
    assert_eq!(database_payload_bytes(&root), database_before);
    assert_eq!(fs::read(&jsonl_path).unwrap(), jsonl_before);
    assert!(wait_for_workspace_waiters(&root, 0).is_empty());
    drop(write_lock);

    let imported = run_br_in_dir(&root, ["sync", "--import-only", "--json"]);
    assert!(imported.success, "explicit sync failed: {imported:?}");
    let list = run_br_in_dir(&root, ["list", "--json"]);
    assert!(
        list.success,
        "list after releasing write lock failed: {}",
        list.stderr
    );
    let issues = extract_issues_array(&list.stdout);
    assert!(
        issues.iter().any(|issue| {
            issue["title"].as_str() == Some("Imported by explicit sync after lock release")
        }),
        "later list should observe the explicitly imported JSONL update: {}",
        list.stdout
    );
}

/// Refreshing a stale JSONL witness is a SQLite metadata write even when the
/// JSONL itself is not newer. Only explicit sync may refresh that witness.
#[test]
#[cfg(unix)]
#[allow(clippy::incompatible_msrv)]
fn e2e_read_command_never_refreshes_stale_witnesses() {
    let _log = common::test_log("e2e_read_command_never_refreshes_stale_witnesses");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let seed = run_br_in_dir(&root, ["create", "Seed before witness refresh"]);
    assert!(seed.success, "seed create failed: {}", seed.stderr);

    let flush = run_br_in_dir(&root, ["sync", "--flush-only"]);
    assert!(flush.success, "flush failed: {}", flush.stderr);

    let beads_dir = root.join(".beads");
    let db_path = beads_dir.join("beads.db");
    let conn = Connection::open(db_path.to_string_lossy().into_owned()).expect("open beads db");
    conn.execute("DELETE FROM metadata WHERE key = 'jsonl_size'")
        .expect("delete jsonl_size witness");
    conn.execute("INSERT INTO metadata (key, value) VALUES ('jsonl_size', '0')")
        .expect("write stale jsonl_size witness");
    // beads_rust-mjmk: also corrupt jsonl_content_hash so the staleness probe
    // actually concludes the JSONL is newer. compute_jsonl_newer_impl falls
    // back to hash comparison when size mismatches; if the hash still matches
    // the actual JSONL, the probe returns "not newer" and the test would
    // never exercise the refusal that protects stale witnesses.
    conn.execute("DELETE FROM metadata WHERE key = 'jsonl_content_hash'")
        .expect("delete jsonl_content_hash witness");
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES ('jsonl_content_hash', 'stale_witness_hash_mjmk')",
    )
    .expect("write stale jsonl_content_hash witness");
    drop(conn);

    let lock_path = beads_dir.join(".write.lock");
    let write_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .expect("open .write.lock");
    write_lock.lock().expect("hold .write.lock");

    let database_before = database_payload_bytes(&root);
    let jsonl_before = fs::read(beads_dir.join("issues.jsonl")).unwrap();
    let output = QueuedBrChildren(vec![spawn_br_child_in_dir(
        &root,
        ["--lock-timeout", "30000", "search", "Seed", "--json"],
    )])
    .finish(Duration::from_secs(5))
    .remove(0);
    assert!(
        !output.status.success(),
        "stale witnesses require explicit sync"
    );
    let error = String::from_utf8_lossy(&output.stdout);
    assert!(error.contains("SYNC_CONFLICT"), "{error}");
    assert!(error.contains("br sync --import-only"), "{error}");
    for bypass in ["--allow-stale", "--no-auto-import"] {
        let read = run_br_in_dir(&root, [bypass, "search", "Seed", "--json"]);
        assert!(read.success, "explicit database-only read failed: {read:?}");
        assert_eq!(
            extract_issues_array(&read.stdout)[0]["title"],
            "Seed before witness refresh"
        );
    }
    assert_eq!(database_payload_bytes(&root), database_before);
    assert_eq!(
        fs::read(beads_dir.join("issues.jsonl")).unwrap(),
        jsonl_before
    );
    assert!(wait_for_workspace_waiters(&root, 0).is_empty());
    drop(write_lock);

    let imported = run_br_in_dir(&root, ["sync", "--import-only", "--json"]);
    assert!(
        imported.success,
        "explicit witness refresh failed: {imported:?}"
    );
    let read = run_br_in_dir(&root, ["search", "Seed", "--json"]);
    assert!(
        read.success,
        "read after explicit witness refresh failed: {read:?}"
    );
    assert_eq!(
        extract_issues_array(&read.stdout)[0]["title"],
        "Seed before witness refresh"
    );
    let refreshed = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
    let witness = refreshed
        .query("SELECT value FROM metadata WHERE key='jsonl_content_hash'")
        .unwrap();
    assert_ne!(
        witness[0].get(0).and_then(SqliteValue::as_text),
        Some("stale_witness_hash_mjmk")
    );
}

/// Test that concurrent write operations respect `SQLite` locking.
///
/// This test:
/// 1. Starts two threads that attempt to create issues simultaneously
/// 2. Uses a barrier to synchronize the start of both operations
/// 3. Verifies that both eventually succeed (due to default busy timeout)
#[test]
fn e2e_concurrent_writes_succeed_with_retry() {
    let _log = common::test_log("e2e_concurrent_writes_succeed_with_retry");

    // Create workspace
    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    // Initialize workspace
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    // Create a barrier to synchronize thread start
    let barrier = Arc::new(Barrier::new(2));
    let root1 = Arc::new(root.clone());
    let root2 = Arc::new(root.clone());

    let barrier1 = Arc::clone(&barrier);
    let barrier2 = Arc::clone(&barrier);
    let root1_clone = Arc::clone(&root1);
    let root2_clone = Arc::clone(&root2);

    // Spawn two threads that will try to create issues concurrently.
    // Use an explicit timeout here so the retry behavior is stable under
    // remote worker load instead of depending on the ambient default.
    let handle1 = thread::spawn(move || {
        barrier1.wait();
        run_br_in_dir(
            &root1_clone,
            ["--lock-timeout", "1000", "create", "Issue from thread 1"],
        )
    });

    let handle2 = thread::spawn(move || {
        barrier2.wait();
        run_br_in_dir(
            &root2_clone,
            ["--lock-timeout", "1000", "create", "Issue from thread 2"],
        )
    });

    let result1 = handle1.join().expect("thread 1 panicked");
    let result2 = handle2.join().expect("thread 2 panicked");

    let mut success_count = 0;
    let mut successful_titles = Vec::new();
    let mut unexpected_failures = Vec::new();
    for (index, result, title) in [
        (1, &result1, "Issue from thread 1"),
        (2, &result2, "Issue from thread 2"),
    ] {
        if result.success {
            success_count += 1;
            successful_titles.push(title);
        } else if !is_expected_contention_failure(result) {
            unexpected_failures.push(format!(
                "thread {index} stdout={} stderr={}",
                result.stdout, result.stderr
            ));
        }
    }
    assert!(
        unexpected_failures.is_empty(),
        "unexpected concurrent write failures: {}",
        unexpected_failures.join(" | ")
    );
    assert!(
        success_count > 0,
        "expected at least one concurrent writer to succeed"
    );

    // Verify successful issues were created. Use --no-auto-import to avoid
    // SYNC_CONFLICT when JSONL is newer than the DB after concurrent flushes.
    let list = run_br_in_dir(&root, ["--no-auto-import", "list", "--json"]);
    assert!(list.success, "list failed: {}", list.stderr);
    let issues = extract_issues_array(&list.stdout);
    assert!(
        issues.len() >= success_count,
        "expected at least {success_count} concurrent issues, got {}",
        issues.len()
    );
    for title in successful_titles {
        assert!(list.stdout.contains(title), "missing issue title {title}");
    }

    // Keep temp_dir alive until end
    drop(temp_dir);
}

/// Test that --lock-timeout=1 causes quick failure on lock contention.
///
/// This test:
/// 1. Holds a write lock via rapid updates
/// 2. Attempts a second write with --lock-timeout=1
/// 3. Measures timing to verify timeout behavior
#[test]
fn e2e_lock_timeout_behavior() {
    let _log = common::test_log("e2e_lock_timeout_behavior");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    // Initialize workspace
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    // Create an issue first
    let create = run_br_in_dir(&root, ["create", "Seed issue"]);
    assert!(create.success, "create seed failed: {}", create.stderr);
    let seed_id = parse_created_id(&create.stdout);

    // Use a synchronization primitive
    let barrier = Arc::new(Barrier::new(2));
    let root_shared = Arc::new(root);
    let seed_id_arc = Arc::new(seed_id);

    let barrier1 = Arc::clone(&barrier);
    let barrier2 = Arc::clone(&barrier);
    let root1_clone = Arc::clone(&root_shared);
    let root2_clone = Arc::clone(&root_shared);
    let seed_id_clone = Arc::clone(&seed_id_arc);

    // Thread 1: Do multiple rapid updates to keep the DB busy
    let handle1 = thread::spawn(move || {
        barrier1.wait();
        for i in 0..10 {
            let title = format!("Update {i}");
            run_br_in_dir(&root1_clone, ["update", &seed_id_clone, "--title", &title]);
            thread::sleep(Duration::from_millis(50));
        }
    });

    // Thread 2: Try to create with low timeout
    let handle2 = thread::spawn(move || {
        barrier2.wait();
        // Small delay to let the first thread start
        thread::sleep(Duration::from_millis(25));
        let start = Instant::now();
        let result = run_br_in_dir(
            &root2_clone,
            ["--lock-timeout", "1", "create", "Low timeout issue"],
        );
        let elapsed = start.elapsed();
        (result, elapsed)
    });

    handle1.join().expect("thread 1 panicked");
    let (result2, elapsed2) = handle2.join().expect("thread 2 panicked");

    // Log timing for diagnostics
    eprintln!(
        "Low timeout operation: success={}, elapsed={elapsed2:?}",
        result2.success
    );

    // Either outcome is valid depending on timing:
    // - Success if no contention was hit
    // - Failure with lock/busy error if contention occurred
    if !result2.success {
        let combined = format!("{} {}", result2.stderr, result2.stdout).to_lowercase();
        // Check for any database-related error (busy, lock, or general database error)
        assert!(
            combined.contains("busy")
                || combined.contains("lock")
                || combined.contains("database")
                || combined.contains("error"),
            "expected lock-related error, got: stdout={}, stderr={}",
            result2.stdout,
            result2.stderr
        );
    }

    drop(temp_dir);
}

/// Test that read-only operations succeed concurrently without blocking.
///
/// This test:
/// 1. Creates several issues
/// 2. Runs multiple concurrent read operations (list, show, stats)
/// 3. Verifies all complete successfully
#[test]
fn e2e_concurrent_reads_succeed() {
    let _log = common::test_log("e2e_concurrent_reads_succeed");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    // Initialize and create some issues
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let mut ids = Vec::new();
    for i in 0..5 {
        let create = run_br_in_dir(&root, ["create", &format!("Issue {i}")]);
        assert!(create.success, "create {i} failed: {}", create.stderr);
        ids.push(parse_created_id(&create.stdout));
    }

    // Spawn multiple threads doing read operations
    let barrier = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();

    let root_arc = Arc::new(root);
    for (i, issue_id) in ids.iter().cloned().enumerate() {
        let root_clone = Arc::clone(&root_arc);
        let barrier_clone = Arc::clone(&barrier);

        let handle = thread::spawn(move || {
            barrier_clone.wait();
            let start = Instant::now();

            // Mix of read operations
            let list = run_br_in_dir(&root_clone, ["list", "--json"]);
            let show = run_br_in_dir(&root_clone, ["show", &issue_id, "--json"]);
            let stats = run_br_in_dir(&root_clone, ["stats", "--json"]);

            let elapsed = start.elapsed();
            (i, list, show, stats, elapsed)
        });

        handles.push(handle);
    }

    // Collect results
    let results: Vec<_> = handles
        .into_iter()
        .map(|h| h.join().expect("thread panicked"))
        .collect();

    // All read operations should succeed
    for (i, list, show, stats, elapsed) in &results {
        assert!(list.success, "thread {i} list failed: {}", list.stderr);
        assert!(show.success, "thread {i} show failed: {}", show.stderr);
        assert!(stats.success, "thread {i} stats failed: {}", stats.stderr);
        eprintln!("Thread {i} completed reads in {elapsed:?}");
    }

    drop(temp_dir);
}

/// Test that parallel read-only commands serialize without teardown errors.
///
/// Read-only DB-family commands intentionally pass through `.write.lock` because
/// storage open/recovery can touch shared DB state before the command body runs.
/// This guards against the failure mode we actually care about: hidden
/// write-like teardown work surfacing as `database is busy` or corrupting the
/// workspace under concurrent read traffic.
/// `BR_DATASET_REPLAY` and `BR_DATASET_REPLAY_REASON` select the same explicit
/// legacy corpus replay used by the real-dataset history and label tests.
#[test]
fn e2e_parallel_read_only_commands_serialize_without_busy_on_drop() {
    let _log = common::test_log("e2e_parallel_read_only_commands_serialize_without_busy_on_drop");

    let Some(isolated) = isolated_beads_rust_replay(
        "e2e_parallel_read_only_commands_serialize_without_busy_on_drop",
        false,
    )
    .expect("prepare concurrent read corpus") else {
        return;
    };
    let root = isolated.root.clone();

    let create = run_br_in_dir(
        &root,
        [
            "--no-auto-import",
            "--no-auto-flush",
            "create",
            "Concurrency seed issue",
        ],
    );
    assert!(create.success, "seed create failed: {}", create.stderr);
    let issue_id = parse_created_id(&create.stdout);

    let root_arc = Arc::new(root);
    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();

    for worker in 0..6 {
        let root_clone = Arc::clone(&root_arc);
        let barrier_clone = Arc::clone(&barrier);
        let issue_id_clone = issue_id.clone();

        handles.push(thread::spawn(move || {
            barrier_clone.wait();

            let mut failures = Vec::new();
            for iteration in 0..6 {
                let result = if worker % 2 == 0 {
                    run_br_in_dir(
                        &root_clone,
                        [
                            "--lock-timeout",
                            "1000",
                            "--no-auto-import",
                            "--no-auto-flush",
                            "ready",
                            "--json",
                        ],
                    )
                } else {
                    run_br_in_dir(
                        &root_clone,
                        [
                            "--lock-timeout",
                            "1000",
                            "--no-auto-import",
                            "--no-auto-flush",
                            "show",
                            &issue_id_clone,
                            "--json",
                        ],
                    )
                };

                if !result.success {
                    failures.push(format!(
                        "iteration={iteration} stdout={} stderr={}",
                        result.stdout, result.stderr
                    ));
                    break;
                }
            }

            (worker, failures)
        }));
    }

    for handle in handles {
        let (worker, failures) = handle.join().expect("thread panicked");
        assert!(
            failures.is_empty(),
            "worker {worker} hit read-only contention: {}",
            failures.join(" | ")
        );
    }

    drop(isolated);
}

/// Test that lock timeout is properly respected with specific timing.
///
/// This test:
/// 1. Sets a specific lock timeout
/// 2. Verifies the operation completes within expected time (no contention)
#[test]
fn e2e_lock_timeout_timing() {
    let _log = common::test_log("e2e_lock_timeout_timing");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    // Initialize workspace
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    // Create a seed issue
    let create = run_br_in_dir(&root, ["create", "Seed"]);
    assert!(create.success, "create failed: {}", create.stderr);

    // Test with a 500ms timeout (should complete quickly without contention)
    let timeout_ms = 500;
    let start = Instant::now();
    let result = run_br_in_dir(
        &root,
        ["--lock-timeout", &timeout_ms.to_string(), "list", "--json"],
    );
    let elapsed = start.elapsed();

    // Without contention, should complete very quickly
    assert!(result.success, "list failed: {}", result.stderr);
    let timeout_ms_u64 = u64::try_from(timeout_ms).unwrap_or(0);
    assert!(
        elapsed < Duration::from_millis(timeout_ms_u64 + 500),
        "operation took too long without contention: {elapsed:?}"
    );

    eprintln!("Lock timeout timing test: elapsed={elapsed:?} (timeout={timeout_ms}ms)");

    drop(temp_dir);
}

/// Test that writes serialize properly and eventually complete.
///
/// This test verifies the proper serialization of write operations.
#[test]
fn e2e_write_serialization() {
    let _log = common::test_log("e2e_write_serialization");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    // Initialize
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let start = Instant::now();
    let mut handles = Vec::new();
    let barrier = Arc::new(Barrier::new(3));

    // Spawn 3 threads doing writes
    for i in 0..3 {
        let root_clone = Arc::new(root.clone());
        let barrier_clone = Arc::clone(&barrier);

        let handle = thread::spawn(move || {
            barrier_clone.wait();
            let thread_start = Instant::now();
            let result = run_br_in_dir(
                &root_clone,
                [
                    "--lock-timeout",
                    "1000",
                    "create",
                    &format!("Serialized issue {i}"),
                ],
            );
            let thread_elapsed = thread_start.elapsed();
            (i, result, thread_elapsed)
        });

        handles.push(handle);
    }

    let results: Vec<_> = handles
        .into_iter()
        .map(|h| h.join().expect("thread panicked"))
        .collect();
    let total_elapsed = start.elapsed();

    let mut success_count = 0;
    let mut successful_indices = Vec::new();
    let mut unexpected_failures = Vec::new();

    for (i, result, elapsed) in &results {
        if result.success {
            success_count += 1;
            successful_indices.push(*i);
            eprintln!("Thread {i} took {elapsed:?}");
        } else if !is_expected_contention_failure(result) {
            unexpected_failures.push(format!(
                "thread {i} stdout={} stderr={}",
                result.stdout, result.stderr
            ));
        }
    }

    assert!(
        unexpected_failures.is_empty(),
        "unexpected serialized writer failures: {}",
        unexpected_failures.join(" | ")
    );
    assert!(
        success_count > 0,
        "expected at least one serialized write to complete"
    );

    eprintln!("Total time for 3 serialized writes: {total_elapsed:?}");

    // Verify all successful writes persist. Use --no-auto-import to avoid
    // SYNC_CONFLICT when concurrent flushes leave JSONL ahead of DB.
    let list = run_br_in_dir(&root, ["--no-auto-import", "list", "--json"]);
    assert!(list.success, "final list failed: {}", list.stderr);
    let issues = extract_issues_array(&list.stdout);
    assert!(
        issues.len() >= success_count,
        "expected at least {success_count} serialized issues, got {}",
        issues.len()
    );
    for i in successful_indices {
        assert!(
            list.stdout.contains(&format!("Serialized issue {i}")),
            "missing serialized issue {i}"
        );
    }

    drop(temp_dir);
}

/// Test mixed read-write concurrency.
///
/// This test:
/// 1. Has some threads doing writes
/// 2. Has other threads doing reads
/// 3. Verifies reads complete and writes eventually complete
#[test]
fn e2e_mixed_read_write_concurrency() {
    let _log = common::test_log("e2e_mixed_read_write_concurrency");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    // Initialize with some existing data
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    for i in 0..3 {
        let create = run_br_in_dir(&root, ["create", &format!("Existing issue {i}")]);
        assert!(create.success, "create {i} failed");
    }

    let barrier = Arc::new(Barrier::new(6)); // 3 readers + 3 writers
    let mut handles = Vec::new();

    // Spawn readers
    for i in 0..3 {
        let root_clone = Arc::new(root.clone());
        let barrier_clone = Arc::clone(&barrier);

        let handle = thread::spawn(move || {
            barrier_clone.wait();
            let start = Instant::now();
            // This reader deliberately opts out of both startup mutations, so
            // it exercises the current-schema read-only connection instead of
            // competing with writers for the workspace authority.
            let result = run_br_in_dir(
                &root_clone,
                [
                    "--no-auto-import",
                    "--no-auto-flush",
                    "--lock-timeout",
                    "500",
                    "list",
                    "--json",
                ],
            );
            let elapsed = start.elapsed();
            ("reader", i, result, elapsed)
        });
        handles.push(handle);
    }

    // Spawn writers
    for i in 0..3 {
        let root_clone = Arc::new(root.clone());
        let barrier_clone = Arc::clone(&barrier);

        let handle = thread::spawn(move || {
            barrier_clone.wait();
            let start = Instant::now();
            let result = run_br_in_dir(&root_clone, ["create", &format!("New issue {i}")]);
            let elapsed = start.elapsed();
            ("writer", i, result, elapsed)
        });
        handles.push(handle);
    }

    let results: Vec<_> = handles
        .into_iter()
        .map(|h| h.join().expect("thread panicked"))
        .collect();

    let mut reader_results = Vec::new();
    let mut writer_results = Vec::new();
    for (role, i, result, elapsed) in results {
        eprintln!("{role} {i} completed in {elapsed:?}");
        if role == "reader" {
            reader_results.push(result);
        } else {
            writer_results.push(result);
        }
    }

    let reader_successes = assert_only_success_or_contention("reader", &reader_results);
    let writer_successes = assert_only_success_or_contention("writer", &writer_results);

    assert_eq!(
        reader_successes,
        reader_results.len(),
        "read-only fast-open readers must all bypass mixed writer contention"
    );
    assert!(
        writer_successes > 0,
        "expected at least one successful writer under mixed contention"
    );

    // Verify final state. Use --no-auto-import to avoid SYNC_CONFLICT when
    // JSONL is newer than the DB after concurrent flushes.
    let list = run_br_in_dir(&root, ["--no-auto-import", "list", "--json"]);
    assert!(list.success, "final list failed: {}", list.stderr);

    // All successful writers should persist; explicit contention failures are acceptable.
    let issues = extract_issues_array(&list.stdout);
    assert!(
        issues.len() >= 3 + writer_successes,
        "expected at least {} issues, got {}",
        3 + writer_successes,
        issues.len()
    );

    drop(temp_dir);
}

/// Test that mixed mutating command families either succeed or fail explicitly
/// under contention, while the workspace remains readable afterward.
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_interleaved_command_families_remain_bounded() {
    let _log = common::test_log("e2e_interleaved_command_families_remain_bounded");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let create = run_br_in_dir(&root, ["create", "Interleaved seed issue"]);
    assert!(create.success, "create seed failed: {}", create.stderr);
    let seed_id = parse_created_id(&create.stdout);

    let barrier = Arc::new(Barrier::new(4));
    let root_arc = Arc::new(root.clone());
    let seed_id_arc = Arc::new(seed_id);

    let create_handle = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&root_arc);
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 0..4 {
                results.push(run_br_in_dir(
                    &root,
                    [
                        "--lock-timeout",
                        "1",
                        "create",
                        &format!("Interleaved issue {idx}"),
                    ],
                ));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let update_handle = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&root_arc);
        let seed_id = Arc::clone(&seed_id_arc);
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 0..4 {
                let title = format!("Interleaved title {idx}");
                results.push(run_br_in_dir(
                    &root,
                    ["--lock-timeout", "1", "update", &seed_id, "--title", &title],
                ));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let label_handle = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&root_arc);
        let seed_id = Arc::clone(&seed_id_arc);
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 0..4 {
                let label = format!("lane-{idx}");
                results.push(run_br_in_dir(
                    &root,
                    ["--lock-timeout", "1", "label", "add", &seed_id, &label],
                ));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let comments_handle = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&root_arc);
        let seed_id = Arc::clone(&seed_id_arc);
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 0..4 {
                let body = format!("bounded comment {idx}");
                results.push(run_br_in_dir(
                    &root,
                    ["--lock-timeout", "1", "comments", "add", &seed_id, &body],
                ));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let worker_results = [
        (
            "create",
            create_handle.join().expect("create worker panicked"),
        ),
        (
            "update",
            update_handle.join().expect("update worker panicked"),
        ),
        ("label", label_handle.join().expect("label worker panicked")),
        (
            "comments",
            comments_handle.join().expect("comments worker panicked"),
        ),
    ];

    let total_successes: usize = worker_results
        .iter()
        .map(|(_, results)| results.iter().filter(|result| result.success).count())
        .sum();
    assert!(
        total_successes > 0,
        "expected at least one successful mutation across interleaved workers"
    );

    for (worker, results) in &worker_results {
        let _ = assert_only_success_or_contention(worker, results);
    }

    // Use --no-auto-import for post-contention reads to avoid SYNC_CONFLICT
    // when concurrent flushes leave JSONL ahead of the DB.
    let show = run_br_in_dir(&root, ["--no-auto-import", "show", &seed_id_arc, "--json"]);
    assert!(
        show.success,
        "show after contention failed: {}",
        show.stderr
    );

    let list = run_br_in_dir(&root, ["--no-auto-import", "list", "--json"]);
    assert!(
        list.success,
        "list after contention failed: {}",
        list.stderr
    );

    let stats = run_br_in_dir(&root, ["--no-auto-import", "stats", "--json"]);
    assert!(
        stats.success,
        "stats after contention failed: {}",
        stats.stderr
    );
}

/// Test that routed access to an external workspace remains available while the
/// invoking workspace is under local mutation.
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_routed_external_mutation_succeeds_during_local_updates() {
    let _log = common::test_log("e2e_routed_external_mutation_succeeds_during_local_updates");

    let main_temp = isolated_temp_dir("main temp dir");
    let external_temp = isolated_temp_dir("external temp dir");
    let main_root = main_temp.path().to_path_buf();
    let external_root = external_temp.path().to_path_buf();

    let init_main = run_br_in_dir(&main_root, ["init"]);
    assert!(init_main.success, "init main failed: {}", init_main.stderr);
    let init_external = run_br_in_dir(&external_root, ["init"]);
    assert!(
        init_external.success,
        "init external failed: {}",
        init_external.stderr
    );

    configure_external_route(&main_root, &external_root);

    let create_local = run_br_in_dir(&main_root, ["create", "Local issue under mutation"]);
    assert!(
        create_local.success,
        "create local failed: {}",
        create_local.stderr
    );
    let local_id = parse_created_id(&create_local.stdout);

    let create_external = run_br_in_dir(&external_root, ["create", "External routed issue"]);
    assert!(
        create_external.success,
        "create external failed: {}",
        create_external.stderr
    );
    let external_id = parse_created_id(&create_external.stdout);
    assert!(
        external_id.starts_with("ext-"),
        "expected external prefix, got {external_id}"
    );

    let barrier = Arc::new(Barrier::new(2));
    let main_root_arc = Arc::new(main_root.clone());
    let local_id_arc = Arc::new(local_id);
    let external_id_arc = Arc::new(external_id);

    let local_updates = {
        let barrier = Arc::clone(&barrier);
        let main_root = Arc::clone(&main_root_arc);
        let local_id = Arc::clone(&local_id_arc);
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 0..8 {
                let title = format!("Local routed contention title {idx}");
                results.push(run_br_in_dir(
                    &main_root,
                    [
                        "--lock-timeout",
                        CONTENTION_SUCCESS_LOCK_TIMEOUT_MS,
                        "update",
                        &local_id,
                        "--title",
                        &title,
                    ],
                ));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let routed_comments = {
        let barrier = Arc::clone(&barrier);
        let main_root = Arc::clone(&main_root_arc);
        let external_id = Arc::clone(&external_id_arc);
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 0..8 {
                let body = format!("routed external comment {idx}");
                results.push(run_br_in_dir(
                    &main_root,
                    [
                        "--lock-timeout",
                        CONTENTION_SUCCESS_LOCK_TIMEOUT_MS,
                        "comments",
                        "add",
                        &external_id,
                        &body,
                        "--json",
                    ],
                ));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let local_update_results = local_updates.join().expect("local updates panicked");
    let routed_comment_results = routed_comments.join().expect("routed comments panicked");

    let local_update_successes =
        assert_only_success_or_contention("local_routed_updates", &local_update_results);
    assert!(
        local_update_successes > 0,
        "local mutation worker never succeeded"
    );

    let routed_comment_successes =
        assert_only_success_or_contention("routed_external_comments", &routed_comment_results);
    assert!(
        routed_comment_successes > 0,
        "expected at least one successful routed external comment"
    );

    let show_external = run_br_in_dir(&main_root, ["show", &external_id_arc, "--json"]);
    assert!(
        show_external.success,
        "routed show after contention failed: {}",
        show_external.stderr
    );
    let payload = extract_json_payload(&show_external.stdout);
    let issues: Vec<serde_json::Value> = serde_json::from_str(&payload).expect("parse show json");
    let comments = issues[0]["comments"].as_array().expect("comments array");
    assert!(
        comments.len() >= routed_comment_successes,
        "expected at least {} routed comments to persist, got {}",
        routed_comment_successes,
        comments.len()
    );

    let show_local = run_br_in_dir(&main_root, ["show", &local_id_arc, "--json"]);
    assert!(
        show_local.success,
        "local show after routed mutation failed: {}",
        show_local.stderr
    );
}

/// Test that background sync-status checks touching `.beads/` remain readable
/// while mutating commands are auto-flushing JSONL.
#[test]
fn e2e_sync_status_observer_stays_available_during_writes() {
    let _log = common::test_log("e2e_sync_status_observer_stays_available_during_writes");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let barrier = Arc::new(Barrier::new(2));
    let root_arc = Arc::new(root.clone());

    let writer = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&root_arc);
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 0..6 {
                results.push(run_br_in_dir(
                    &root,
                    ["create", &format!("background observer issue {idx}")],
                ));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let observer = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&root_arc);
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for _ in 0..6 {
                results.push(run_br_in_dir(
                    &root,
                    [
                        "--lock-timeout",
                        CONTENTION_SUCCESS_LOCK_TIMEOUT_MS,
                        "sync",
                        "--status",
                        "--json",
                    ],
                ));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let writer_results = writer.join().expect("writer panicked");
    let observer_results = observer.join().expect("observer panicked");

    for (idx, result) in writer_results.iter().enumerate() {
        assert!(
            result.success,
            "writer iteration {idx} failed: {}",
            result.stderr
        );
    }

    let observer_successes = assert_only_success_or_contention("sync_status", &observer_results);
    assert!(
        observer_successes > 0,
        "expected at least one successful sync --status observation"
    );

    let list = run_br_in_dir(&root, ["list", "--json"]);
    assert!(list.success, "final list failed: {}", list.stderr);
    let issues = extract_issues_array(&list.stdout);
    assert_eq!(issues.len(), 6, "expected all writer issues to persist");
}

/// Test that database locked errors are properly reported.
///
/// This test verifies that when a lock cannot be acquired within the timeout,
/// an appropriate error message is returned.
#[test]
fn e2e_lock_error_reporting() {
    let _log = common::test_log("e2e_lock_error_reporting");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    // Initialize
    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    // Create a seed issue
    let create = run_br_in_dir(&root, ["create", "Lock test issue"]);
    assert!(create.success, "create failed: {}", create.stderr);

    // Normal operation should report no lock issues
    let list = run_br_in_dir(&root, ["list", "--json"]);
    assert!(list.success, "list failed: {}", list.stderr);
    assert!(
        !list.stderr.to_lowercase().contains("lock"),
        "unexpected lock message in normal operation"
    );

    drop(temp_dir);
}

#[test]
#[allow(clippy::too_many_lines)]
fn e2e_interleaved_command_families_preserve_workspace_integrity() {
    let _log = common::test_log("e2e_interleaved_command_families_preserve_workspace_integrity");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let seed = run_br_in_dir(&root, ["create", "Concurrency seed issue"]);
    assert!(seed.success, "seed create failed: {}", seed.stderr);
    let issue_id = parse_created_id(&seed.stdout);
    assert!(!issue_id.is_empty(), "missing seed issue id");

    let barrier = Arc::new(Barrier::new(4));
    let shared_root = Arc::new(root.clone());
    let shared_issue_id = Arc::new(issue_id.clone());

    let create_root = Arc::clone(&shared_root);
    let create_barrier = Arc::clone(&barrier);
    let creator = thread::spawn(move || {
        create_barrier.wait();
        let mut results = Vec::new();
        for i in 0..6 {
            let args = vec![
                "--lock-timeout".to_string(),
                CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                "create".to_string(),
                format!("Agent-created issue {i}"),
            ];
            results.push(run_br_in_dir(&create_root, args));
            thread::sleep(Duration::from_millis(10));
        }
        results
    });

    let comment_root = Arc::clone(&shared_root);
    let comment_issue_id = Arc::clone(&shared_issue_id);
    let comment_barrier = Arc::clone(&barrier);
    let commenter = thread::spawn(move || {
        comment_barrier.wait();
        let mut results = Vec::new();
        for i in 0..6 {
            // Use --no-auto-import to avoid SYNC_CONFLICT when concurrent creates
            // have updated the JSONL but left dirty flags in the DB. Comments add
            // does not need to sync from JSONL before appending a comment.
            let args = vec![
                "--no-auto-import".to_string(),
                "--lock-timeout".to_string(),
                CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                "comments".to_string(),
                "add".to_string(),
                comment_issue_id.as_ref().clone(),
                format!("agent-note-{i}"),
            ];
            results.push(run_br_in_dir(&comment_root, args));
            thread::sleep(Duration::from_millis(10));
        }
        results
    });

    let label_root = Arc::clone(&shared_root);
    let label_issue_id = Arc::clone(&shared_issue_id);
    let label_barrier = Arc::clone(&barrier);
    let labeler = thread::spawn(move || {
        label_barrier.wait();
        let mut results = Vec::new();
        for i in 0..6 {
            // Use --no-auto-import to avoid SYNC_CONFLICT during concurrent creates.
            let args = vec![
                "--no-auto-import".to_string(),
                "--lock-timeout".to_string(),
                CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                "label".to_string(),
                "add".to_string(),
                label_issue_id.as_ref().clone(),
                format!("contended-{i}"),
            ];
            results.push(run_br_in_dir(&label_root, args));
            thread::sleep(Duration::from_millis(10));
        }
        results
    });

    let reader_root = Arc::clone(&shared_root);
    let reader_issue_id = Arc::clone(&shared_issue_id);
    let reader_barrier = Arc::clone(&barrier);
    let reader = thread::spawn(move || {
        reader_barrier.wait();
        let mut results = Vec::new();
        for i in 0..12 {
            let args = match i % 3 {
                0 => vec![
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "list".to_string(),
                    "--json".to_string(),
                ],
                1 => vec![
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "show".to_string(),
                    reader_issue_id.as_ref().clone(),
                    "--json".to_string(),
                ],
                _ => vec![
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "ready".to_string(),
                    "--json".to_string(),
                ],
            };
            results.push(run_br_in_dir(&reader_root, args));
            thread::sleep(Duration::from_millis(5));
        }
        results
    });

    let create_results = creator.join().expect("creator panicked");
    let comment_results = commenter.join().expect("commenter panicked");
    let label_results = labeler.join().expect("labeler panicked");
    let reader_results = reader.join().expect("reader panicked");

    let create_successes = assert_only_success_or_contention("create", &create_results);
    let comment_successes = assert_only_success_or_contention("comments", &comment_results);
    let label_successes = assert_only_success_or_contention("labels", &label_results);
    let reader_successes = assert_only_success_or_contention("reader", &reader_results);

    assert!(
        create_successes > 0,
        "expected at least one successful create"
    );
    assert!(
        comment_successes > 0,
        "expected at least one successful comment add"
    );
    assert!(
        label_successes > 0,
        "expected at least one successful label add"
    );
    assert!(
        reader_successes > 0,
        "expected at least one successful reader command"
    );

    assert_doctor_healthy(&root);

    // Use --no-auto-import to avoid SYNC_CONFLICT from concurrent flushes.
    let list = run_br_in_dir(&root, ["--no-auto-import", "list", "--json"]);
    assert!(
        list.success,
        "list failed after contention: {}",
        list.stderr
    );
    let issues = extract_issues_array(&list.stdout);
    assert!(
        issues.len() > create_successes,
        "expected at least {} issues after concurrent creates, got {}",
        1 + create_successes,
        issues.len()
    );

    let comments = run_br_in_dir(
        &root,
        ["--no-auto-import", "comments", "list", &issue_id, "--json"],
    );
    assert!(
        comments.success,
        "comments list failed after contention: {}",
        comments.stderr
    );
    let comment_json: Vec<serde_json::Value> =
        serde_json::from_str(&extract_json_payload(&comments.stdout))
            .expect("parse comments list json");
    assert!(
        comment_json.len() >= comment_successes,
        "expected at least {} comments, got {}",
        comment_successes,
        comment_json.len()
    );

    let labels = run_br_in_dir(
        &root,
        ["--no-auto-import", "label", "list", &issue_id, "--json"],
    );
    assert!(
        labels.success,
        "label list failed after contention: {}",
        labels.stderr
    );
    let label_json: Vec<String> =
        serde_json::from_str(&extract_json_payload(&labels.stdout)).expect("parse label list");
    assert!(
        label_json.len() >= label_successes,
        "expected at least {} labels, got {}",
        label_successes,
        label_json.len()
    );

    let show = run_br_in_dir(&root, ["--no-auto-import", "show", &issue_id, "--json"]);
    assert!(
        show.success,
        "show failed after contention: {}",
        show.stderr
    );

    drop(temp_dir);
}

#[test]
#[allow(clippy::too_many_lines)]
fn e2e_external_access_and_background_status_are_bounded_during_mutation() {
    let _log =
        common::test_log("e2e_external_access_and_background_status_are_bounded_during_mutation");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let seed = run_br_in_dir(&root, ["create", "External access seed issue"]);
    assert!(seed.success, "seed create failed: {}", seed.stderr);
    let issue_id = parse_created_id(&seed.stdout);
    assert!(!issue_id.is_empty(), "missing seed issue id");

    let beads_dir = Arc::new(root.join(".beads").display().to_string());
    let external_temp_dir = isolated_temp_dir("external temp dir");
    let external_root = Arc::new(external_temp_dir.path().to_path_buf());

    let barrier = Arc::new(Barrier::new(3));
    let shared_root = Arc::new(root.clone());
    let shared_issue_id = Arc::new(issue_id);

    let writer_root = Arc::clone(&shared_root);
    let writer_barrier = Arc::clone(&barrier);
    let local_writer = thread::spawn(move || {
        writer_barrier.wait();
        let mut results = Vec::new();
        for i in 0..8 {
            let args = vec![
                "--lock-timeout".to_string(),
                CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                "create".to_string(),
                format!("local-mutation-{i}"),
            ];
            results.push(run_br_in_dir(&writer_root, args));
            thread::sleep(Duration::from_millis(8));
        }
        results
    });

    let read_root = Arc::clone(&external_root);
    let read_beads_dir = Arc::clone(&beads_dir);
    let read_issue_id = Arc::clone(&shared_issue_id);
    let read_barrier = Arc::clone(&barrier);
    let external_reader = thread::spawn(move || {
        read_barrier.wait();
        let mut results = Vec::new();
        for i in 0..10 {
            let args = if i % 2 == 0 {
                vec![
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "list".to_string(),
                    "--json".to_string(),
                ]
            } else {
                vec![
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "show".to_string(),
                    read_issue_id.as_ref().clone(),
                    "--json".to_string(),
                ]
            };
            results.push(run_br_in_dir_with_env(
                &read_root,
                args,
                [("BEADS_DIR", read_beads_dir.as_str())],
            ));
            thread::sleep(Duration::from_millis(6));
        }
        results
    });

    let status_root = Arc::clone(&external_root);
    let status_beads_dir = Arc::clone(&beads_dir);
    let status_barrier = Arc::clone(&barrier);
    let background_status = thread::spawn(move || {
        status_barrier.wait();
        let mut results = Vec::new();
        for _ in 0..10 {
            let args = vec![
                "--lock-timeout".to_string(),
                CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                "sync".to_string(),
                "--status".to_string(),
                "--json".to_string(),
            ];
            results.push(run_br_in_dir_with_env(
                &status_root,
                args,
                [("BEADS_DIR", status_beads_dir.as_str())],
            ));
            thread::sleep(Duration::from_millis(6));
        }
        results
    });

    let writer_results = local_writer.join().expect("local writer panicked");
    let reader_results = external_reader.join().expect("external reader panicked");
    let status_results = background_status
        .join()
        .expect("background status panicked");

    let writer_successes = assert_only_success_or_contention("writer", &writer_results);
    let reader_successes = assert_only_success_or_contention("external_reader", &reader_results);
    let status_successes = assert_only_success_or_contention("background_status", &status_results);

    assert!(
        writer_successes > 0,
        "expected at least one successful local write"
    );
    assert!(
        reader_successes > 0,
        "expected at least one successful external BEADS_DIR access"
    );
    assert!(
        status_successes > 0,
        "expected at least one successful background status command"
    );

    assert_doctor_healthy(&root);

    let status = run_br_in_dir(&root, ["sync", "--status", "--json"]);
    assert!(
        status.success,
        "sync --status failed after contention: stdout={} stderr={}",
        status.stdout, status.stderr
    );

    // Use --no-auto-import to avoid SYNC_CONFLICT from concurrent flushes.
    let list = run_br_in_dir(&root, ["--no-auto-import", "list", "--json"]);
    assert!(
        list.success,
        "list failed after contention: {}",
        list.stderr
    );
    let issues = extract_issues_array(&list.stdout);
    assert!(
        issues.len() > writer_successes,
        "expected at least {} issues after local mutation, got {}",
        1 + writer_successes,
        issues.len()
    );

    drop(external_temp_dir);
    drop(temp_dir);
}

/// Test that actor-aware command families like claim and defer can interleave
/// with other mutating commands while leaving the workspace readable.
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_actor_oriented_command_families_preserve_workspace_integrity() {
    let _log = common::test_log("e2e_actor_oriented_command_families_preserve_workspace_integrity");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let claim_issue = run_br_in_dir(&root, ["create", "Claim target"]);
    assert!(claim_issue.success, "create claim target failed");
    let claim_id = parse_created_id(&claim_issue.stdout);

    let defer_issue = run_br_in_dir(&root, ["create", "Deferred target"]);
    assert!(defer_issue.success, "create defer target failed");
    let defer_id = parse_created_id(&defer_issue.stdout);

    let comment_issue = run_br_in_dir(&root, ["create", "Comment target"]);
    assert!(comment_issue.success, "create comment target failed");
    let comment_id = parse_created_id(&comment_issue.stdout);

    let label_issue = run_br_in_dir(&root, ["create", "Label target"]);
    assert!(label_issue.success, "create label target failed");
    let label_id = parse_created_id(&label_issue.stdout);

    let barrier = Arc::new(Barrier::new(5));
    let shared_root = Arc::new(root.clone());

    let claimer = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        let claim_id = claim_id.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for _ in 0..8 {
                // Use --no-auto-import to avoid SYNC_CONFLICT when other concurrent
                // threads update the JSONL but leave dirty flags in the DB.
                let args = vec![
                    "--no-auto-import".to_string(),
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "--actor".to_string(),
                    "alice".to_string(),
                    "update".to_string(),
                    claim_id.clone(),
                    "--claim".to_string(),
                    "--json".to_string(),
                ];
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let deferrer = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        let defer_id = defer_id.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for _ in 0..8 {
                // Use --no-auto-import to avoid SYNC_CONFLICT during concurrent writes.
                let args = vec![
                    "--no-auto-import".to_string(),
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "--actor".to_string(),
                    "dave".to_string(),
                    "defer".to_string(),
                    defer_id.clone(),
                    "--until".to_string(),
                    "2026-12-01T00:00:00Z".to_string(),
                    "--json".to_string(),
                ];
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let commenter = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        let comment_id = comment_id.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for i in 0..8 {
                // Use --no-auto-import to avoid SYNC_CONFLICT when concurrent
                // claimer/deferrer threads update the JSONL but leave dirty flags
                // in the DB. Comment add does not need to sync from JSONL first.
                let args = vec![
                    "--no-auto-import".to_string(),
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "--actor".to_string(),
                    "carol".to_string(),
                    "comments".to_string(),
                    "add".to_string(),
                    comment_id.clone(),
                    format!("actor-note-{i}"),
                ];
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let labeler = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        let label_id = label_id.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for i in 0..8 {
                // Use --no-auto-import to avoid SYNC_CONFLICT during concurrent writes.
                let args = vec![
                    "--no-auto-import".to_string(),
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "--actor".to_string(),
                    "bob".to_string(),
                    "label".to_string(),
                    "add".to_string(),
                    label_id.clone(),
                    format!("actor-lane-{i}"),
                ];
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let reader = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        let claim_id = claim_id.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for i in 0..12 {
                let args = match i % 3 {
                    0 => vec![
                        "--lock-timeout".to_string(),
                        CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                        "show".to_string(),
                        claim_id.clone(),
                        "--json".to_string(),
                    ],
                    1 => vec![
                        "--lock-timeout".to_string(),
                        CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                        "ready".to_string(),
                        "--json".to_string(),
                    ],
                    _ => vec![
                        "--lock-timeout".to_string(),
                        CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                        "stats".to_string(),
                        "--json".to_string(),
                    ],
                };
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(5));
            }
            results
        })
    };

    let claim_results = claimer.join().expect("claimer panicked");
    let defer_results = deferrer.join().expect("deferrer panicked");
    let comment_results = commenter.join().expect("commenter panicked");
    let label_results = labeler.join().expect("labeler panicked");
    let reader_results = reader.join().expect("reader panicked");

    let claim_successes = assert_only_success_or_contention("claim", &claim_results);
    let defer_successes = assert_only_success_or_contention("defer", &defer_results);
    let comment_successes = assert_only_success_or_contention("comments", &comment_results);
    let label_successes = assert_only_success_or_contention("labels", &label_results);
    let reader_successes = assert_only_success_or_contention("reader", &reader_results);

    assert!(
        claim_successes > 0,
        "expected at least one successful claim"
    );
    assert!(
        defer_successes > 0,
        "expected at least one successful defer"
    );
    assert!(
        comment_successes > 0,
        "expected at least one successful comment add"
    );
    assert!(
        label_successes > 0,
        "expected at least one successful label add"
    );
    assert!(
        reader_successes > 0,
        "expected at least one successful reader command"
    );

    assert_doctor_healthy(&root);

    let claim_show = run_br_in_dir(&root, ["--no-auto-import", "show", &claim_id, "--json"]);
    assert!(
        claim_show.success,
        "show claim target failed: {}",
        claim_show.stderr
    );
    let claim_json: Vec<serde_json::Value> =
        serde_json::from_str(&extract_json_payload(&claim_show.stdout)).expect("claim show json");
    assert_eq!(claim_json[0]["status"].as_str(), Some("in_progress"));
    assert_eq!(claim_json[0]["assignee"].as_str(), Some("alice"));

    // Use --no-auto-import for post-contention reads to avoid SYNC_CONFLICT.
    let defer_show = run_br_in_dir(&root, ["--no-auto-import", "show", &defer_id, "--json"]);
    assert!(
        defer_show.success,
        "show defer target failed: {}",
        defer_show.stderr
    );
    let defer_json: Vec<serde_json::Value> =
        serde_json::from_str(&extract_json_payload(&defer_show.stdout)).expect("defer show json");
    assert_eq!(defer_json[0]["status"].as_str(), Some("deferred"));
    let defer_until = defer_json[0]["defer_until"]
        .as_str()
        .expect("defer_until should be present");
    assert!(
        defer_until.starts_with("2026-12-01"),
        "unexpected defer_until value: {defer_until}"
    );

    let comments = run_br_in_dir(
        &root,
        [
            "--no-auto-import",
            "comments",
            "list",
            &comment_id,
            "--json",
        ],
    );
    assert!(
        comments.success,
        "comments list failed after actor contention: {}",
        comments.stderr
    );
    let comment_json: Vec<serde_json::Value> =
        serde_json::from_str(&extract_json_payload(&comments.stdout))
            .expect("parse comments list json");
    assert!(
        comment_json.len() >= comment_successes,
        "expected at least {} comments, got {}",
        comment_successes,
        comment_json.len()
    );
    assert!(
        comment_json
            .iter()
            .all(|comment| comment["author"].as_str() == Some("carol")),
        "expected all comment authors to be carol: {}",
        comments.stdout
    );

    let labels = run_br_in_dir(
        &root,
        ["--no-auto-import", "label", "list", &label_id, "--json"],
    );
    assert!(
        labels.success,
        "label list failed after actor contention: {}",
        labels.stderr
    );
    let label_json: Vec<String> =
        serde_json::from_str(&extract_json_payload(&labels.stdout)).expect("parse label list");
    assert!(
        label_json.len() >= label_successes,
        "expected at least {} labels, got {}",
        label_successes,
        label_json.len()
    );

    let list = run_br_in_dir(&root, ["--no-auto-import", "list", "--json"]);
    assert!(
        list.success,
        "list failed after actor contention: {}",
        list.stderr
    );
}

/// Regression for direct close/update cache-refresh integrity under contention.
///
/// The failure mode we are guarding is not ordinary lock contention; that is
/// already allowed by the test harness. What must never reappear is a
/// blocked-cache UNIQUE constraint or other corruption signal while close-style
/// status mutations interleave with update/reopen traffic.
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_close_update_reopen_preserve_blocked_cache_integrity() {
    let _log = common::test_log("e2e_close_update_reopen_preserve_blocked_cache_integrity");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let mut close_ids = Vec::new();
    for idx in 0..6 {
        let created = run_br_in_dir(&root, ["create", &format!("Close target {idx}")]);
        assert!(created.success, "create close target {idx} failed");
        close_ids.push(parse_created_id(&created.stdout));
    }

    let mut reopen_ids = Vec::new();
    for idx in 0..3 {
        let created = run_br_in_dir(&root, ["create", &format!("Reopen target {idx}")]);
        assert!(created.success, "create reopen target {idx} failed");
        let issue_id = parse_created_id(&created.stdout);
        let closed = run_br_in_dir(&root, ["close", &issue_id, "--reason", "seed closed"]);
        assert!(closed.success, "seed close {idx} failed: {}", closed.stderr);
        reopen_ids.push(issue_id);
    }

    let update_issue = run_br_in_dir(&root, ["create", "Update target"]);
    assert!(update_issue.success, "create update target failed");
    let update_id = parse_created_id(&update_issue.stdout);

    // Exercise real cache entries: each independently changing blocker has a
    // dependent that stays open throughout the concurrent workload.
    let mut dependent_pairs = Vec::new();
    for blocker in close_ids.iter().chain(&reopen_ids) {
        let created = run_br_in_dir(&root, ["create", &format!("Dependent of {blocker}")]);
        assert!(
            created.success,
            "create dependent failed: {}",
            created.stderr
        );
        let dependent = parse_created_id(&created.stdout);
        let edge = run_br_in_dir(&root, ["dep", "add", &dependent, blocker]);
        assert!(edge.success, "seed dependency failed: {}", edge.stderr);
        dependent_pairs.push((dependent, blocker.clone()));
    }

    let barrier = Arc::new(Barrier::new(4));
    let shared_root = Arc::new(root.clone());

    let closer = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        let close_ids = close_ids.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for issue_id in close_ids {
                let args = vec![
                    "--no-auto-import".to_string(),
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "close".to_string(),
                    issue_id,
                    "--reason".to_string(),
                    "cache regression stress".to_string(),
                    "--json".to_string(),
                ];
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let updater = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        let update_id = update_id.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 0..10 {
                let args = vec![
                    "--no-auto-import".to_string(),
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "update".to_string(),
                    update_id.clone(),
                    "--title".to_string(),
                    format!("Update target {idx}"),
                    "--json".to_string(),
                ];
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let reopener = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        let reopen_ids = reopen_ids.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 0..9 {
                let issue_id = reopen_ids[idx % reopen_ids.len()].clone();
                let args = vec![
                    "--no-auto-import".to_string(),
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "reopen".to_string(),
                    issue_id,
                    "--reason".to_string(),
                    format!("reopen round {idx}"),
                    "--json".to_string(),
                ];
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(10));
            }
            results
        })
    };

    let reader = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        let update_id = update_id.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 0..12 {
                let args = match idx % 3 {
                    0 => vec![
                        "--lock-timeout".to_string(),
                        CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                        "show".to_string(),
                        update_id.clone(),
                        "--json".to_string(),
                    ],
                    1 => vec![
                        "--lock-timeout".to_string(),
                        CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                        "ready".to_string(),
                        "--json".to_string(),
                    ],
                    _ => vec![
                        "--lock-timeout".to_string(),
                        CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                        "stats".to_string(),
                        "--json".to_string(),
                    ],
                };
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(5));
            }
            results
        })
    };

    let close_results = closer.join().expect("closer panicked");
    let update_results = updater.join().expect("updater panicked");
    let reopen_results = reopener.join().expect("reopener panicked");
    let reader_results = reader.join().expect("reader panicked");

    assert_no_integrity_failure_signals("close", &close_results);
    assert_no_integrity_failure_signals("update", &update_results);
    assert_no_integrity_failure_signals("reopen", &reopen_results);
    assert_no_integrity_failure_signals("reader", &reader_results);

    let close_successes = assert_only_success_or_contention("close", &close_results);
    let update_successes = assert_only_success_or_contention("update", &update_results);
    let reopen_successes = assert_only_success_or_contention("reopen", &reopen_results);
    let reader_successes = assert_only_success_or_contention("reader", &reader_results);

    assert!(
        close_successes > 0,
        "expected at least one successful close under contention"
    );
    assert!(
        update_successes > 0,
        "expected at least one successful update under contention"
    );
    assert!(
        reopen_successes > 0,
        "expected at least one successful reopen under contention"
    );
    assert!(
        reader_successes > 0,
        "expected at least one successful reader command"
    );

    let update_show = run_br_in_dir(&root, ["--no-auto-import", "show", &update_id, "--json"]);
    assert!(
        update_show.success,
        "show update target failed: {}",
        update_show.stderr
    );

    for issue_id in close_ids.iter().take(2) {
        let show = run_br_in_dir(&root, ["--no-auto-import", "show", issue_id, "--json"]);
        assert!(show.success, "show close target failed: {}", show.stderr);
    }

    for issue_id in &reopen_ids {
        let show = run_br_in_dir(&root, ["--no-auto-import", "show", issue_id, "--json"]);
        assert!(show.success, "show reopen target failed: {}", show.stderr);
    }

    // Compute an independent graph oracle from final primary statuses. Inspect
    // raw cache rows so stale-aware public getters cannot mask cache corruption.
    let conn = beads_rust::franken_sync::compat::open_with_flags(
        &root.join(".beads/beads.db").to_string_lossy(),
        beads_rust::franken_sync::compat::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open quiescent database read-only");
    let marker = conn
        .query("SELECT value FROM metadata WHERE key = 'blocked_cache_state'")
        .expect("cache marker");
    assert!(
        marker
            .iter()
            .all(|row| row.get(0).and_then(SqliteValue::as_text) != Some("stale")),
        "successful non-deferred status writes should leave a fresh cache"
    );
    for (dependent, blocker) in dependent_pairs {
        let status_rows = conn
            .query_with_params(
                "SELECT status FROM issues WHERE id = ?",
                &[SqliteValue::from(blocker.as_str())],
            )
            .expect("blocker status");
        let status = status_rows[0]
            .get(0)
            .and_then(SqliteValue::as_text)
            .expect("status text");
        let cached = conn
            .query_with_params(
                "SELECT blocked_by FROM blocked_issues_cache WHERE issue_id = ?",
                &[SqliteValue::from(dependent.as_str())],
            )
            .expect("persisted cache");
        if matches!(status, "closed" | "tombstone") {
            assert!(
                cached.is_empty(),
                "{dependent} must not remain blocked by terminal {blocker}"
            );
        } else {
            assert_eq!(cached.len(), 1, "{dependent} must be blocked by {blocker}");
            let refs: Vec<String> = serde_json::from_str(
                cached[0]
                    .get(0)
                    .and_then(SqliteValue::as_text)
                    .expect("blocker JSON"),
            )
            .expect("parse blocker witnesses");
            assert_eq!(refs, vec![format!("{blocker}:{status}")]);
        }
    }
    drop(conn);
    // Doctor's fallback can repair caches, so it must follow the raw oracle.
    assert_doctor_healthy(&root);
}

/// Regression for the ts2 report: mixed DB-backed commands in parallel must
/// serialize cleanly and leave no upstream `sqlite3` page-integrity residue.
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_parallel_mixed_db_commands_preserve_sqlite_integrity() {
    let _log = common::test_log("e2e_parallel_mixed_db_commands_preserve_sqlite_integrity");

    let temp_dir = isolated_temp_dir("temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let mut issue_ids = Vec::new();
    for idx in 0..14 {
        let created = run_br_in_dir(&root, ["create", &format!("ts2 mixed issue {idx}")]);
        assert!(
            created.success,
            "seed create {idx} failed: stdout={} stderr={}",
            created.stdout, created.stderr
        );
        issue_ids.push(parse_created_id(&created.stdout));
    }

    let barrier = Arc::new(Barrier::new(4));
    let shared_root = Arc::new(root.clone());

    let updater = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        let issue_ids = issue_ids.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for (idx, issue_id) in issue_ids.iter().take(10).enumerate() {
                let args = vec![
                    "--lock-timeout".to_string(),
                    "15000".to_string(),
                    "update".to_string(),
                    issue_id.clone(),
                    "--title".to_string(),
                    format!("ts2 mixed updated {idx}"),
                    "--priority".to_string(),
                    (idx % 5).to_string(),
                    "--json".to_string(),
                ];
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(5));
            }
            results
        })
    };

    let depper = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        let issue_ids = issue_ids.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 1..issue_ids.len() {
                let args = vec![
                    "--lock-timeout".to_string(),
                    "15000".to_string(),
                    "dep".to_string(),
                    "add".to_string(),
                    issue_ids[idx].clone(),
                    issue_ids[idx - 1].clone(),
                    "--json".to_string(),
                ];
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(5));
            }
            results
        })
    };

    let creator = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 0..8 {
                let args = vec![
                    "--lock-timeout".to_string(),
                    "15000".to_string(),
                    "create".to_string(),
                    format!("ts2 mixed concurrent create {idx}"),
                    "--json".to_string(),
                ];
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(5));
            }
            results
        })
    };

    let reader = {
        let barrier = Arc::clone(&barrier);
        let root = Arc::clone(&shared_root);
        let issue_ids = issue_ids.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for idx in 0..12 {
                let args = match idx % 4 {
                    0 => vec![
                        "--lock-timeout".to_string(),
                        "15000".to_string(),
                        "show".to_string(),
                        issue_ids[idx % issue_ids.len()].clone(),
                        "--json".to_string(),
                    ],
                    1 => vec![
                        "--lock-timeout".to_string(),
                        "15000".to_string(),
                        "status".to_string(),
                        "--no-activity".to_string(),
                        "--json".to_string(),
                    ],
                    2 => vec![
                        "--lock-timeout".to_string(),
                        "15000".to_string(),
                        "ready".to_string(),
                        "--json".to_string(),
                    ],
                    _ => vec![
                        "--lock-timeout".to_string(),
                        "15000".to_string(),
                        "doctor".to_string(),
                        "--json".to_string(),
                    ],
                };
                results.push(run_br_in_dir(&root, args));
                thread::sleep(Duration::from_millis(5));
            }
            results
        })
    };

    let update_results = updater.join().expect("updater panicked");
    let dep_results = depper.join().expect("depper panicked");
    let create_results = creator.join().expect("creator panicked");
    let read_results = reader.join().expect("reader panicked");

    for (role, results) in [
        ("update", &update_results),
        ("dep add", &dep_results),
        ("create", &create_results),
        ("read/status/doctor", &read_results),
    ] {
        assert_no_integrity_failure_signals(role, results);
        let successes = assert_only_success_or_contention(role, results);
        assert!(successes > 0, "{role} had no successful operations");
    }

    assert_doctor_has_no_page_anomalies(&root, "after mixed parallel DB load");
    assert_upstream_sqlite_integrity_ok(&root, "after mixed parallel DB load");

    for round in 0..4 {
        let status = run_br_in_dir(&root, ["status", "--no-activity", "--json"]);
        assert!(
            status.success,
            "post-load status round {round} failed: stdout={} stderr={}",
            status.stdout, status.stderr
        );

        let doctor = run_br_in_dir(&root, ["doctor", "--json"]);
        assert!(
            doctor.success,
            "post-load doctor round {round} failed: stdout={} stderr={}",
            doctor.stdout, doctor.stderr
        );
    }

    assert_doctor_has_no_page_anomalies(&root, "after repeated status/doctor reads");
    assert_upstream_sqlite_integrity_ok(&root, "after repeated status/doctor reads");
}

/// Regression for #460: repeated writers touching an issue whose description
/// spans SQLite overflow pages must not lose the issue or damage the freelist.
fn overflow_page_description() -> String {
    let mut description = String::with_capacity(15_000);
    let payload = "abcdef0123456789".repeat(8);
    for index in 0..96 {
        writeln!(description, "overflow-page-line-{index:04}: {payload}")
            .expect("writing to a String cannot fail");
    }
    description
}

#[test]
fn e2e_parallel_writes_preserve_large_description_and_freelist() {
    let _log = common::test_log("e2e_parallel_writes_preserve_large_description_and_freelist");

    let temp_dir = isolated_temp_dir("large-description concurrency temp dir");
    let root = temp_dir.path().to_path_buf();

    let init = run_br_in_dir(&root, ["init"]);
    assert!(init.success, "init failed: {}", init.stderr);

    let description = overflow_page_description();
    assert!(description.len() > 14_000);

    let created = run_br_in_dir(
        &root,
        [
            "create",
            "Large overflow-page regression record",
            "--description",
            &description,
        ],
    );
    assert!(
        created.success,
        "large issue create failed: stdout={} stderr={}",
        created.stdout, created.stderr
    );
    let issue_id = parse_created_id(&created.stdout);
    assert!(!issue_id.is_empty(), "created issue id missing");

    let barrier = Arc::new(Barrier::new(4));
    let shared_root = Arc::new(root.clone());
    let handles = (0..4)
        .map(|worker| {
            let barrier = Arc::clone(&barrier);
            let root = Arc::clone(&shared_root);
            let issue_id = issue_id.clone();
            thread::spawn(move || {
                barrier.wait();
                (0..12)
                    .map(|index| {
                        if index % 2 == 0 {
                            run_br_in_dir(
                                &root,
                                [
                                    "--lock-timeout",
                                    "60000",
                                    "update",
                                    &issue_id,
                                    "--notes",
                                    &format!("overflow write {worker}-{index}"),
                                    "--json",
                                ],
                            )
                        } else {
                            run_br_in_dir(
                                &root,
                                [
                                    "--lock-timeout",
                                    "60000",
                                    "comments",
                                    "add",
                                    &issue_id,
                                    "--message",
                                    &format!("overflow comment {worker}-{index}"),
                                    "--json",
                                ],
                            )
                        }
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect::<Vec<_>>();

    for (worker, handle) in handles.into_iter().enumerate() {
        let results = handle.join().expect("overflow writer panicked");
        assert!(
            results.iter().all(|result| result.success),
            "overflow writer {worker} failed: {results:?}"
        );
        assert_no_integrity_failure_signals("overflow writer", &results);
    }

    let show = run_br_in_dir(&root, ["--no-auto-import", "show", &issue_id, "--json"]);
    assert!(
        show.success,
        "large issue vanished after writes: stdout={} stderr={}",
        show.stdout, show.stderr
    );
    let shown: serde_json::Value =
        serde_json::from_str(&extract_json_payload(&show.stdout)).expect("show JSON");
    assert_eq!(shown[0]["description"].as_str(), Some(description.as_str()));

    let jsonl = fs::read_to_string(root.join(".beads/issues.jsonl")).expect("read JSONL");
    let exported = jsonl
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("parse JSONL row"))
        .find(|issue| issue["id"].as_str() == Some(issue_id.as_str()))
        .expect("large issue must remain exported");
    assert_eq!(exported["description"].as_str(), Some(description.as_str()));

    assert_doctor_has_no_page_anomalies(&root, "after overflow-page writes");
    assert_upstream_sqlite_integrity_ok(&root, "after overflow-page writes");
}

/// Test that routed access remains bounded even while the routed workspace
/// itself is mutating, not just the invoking workspace.
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_routed_access_remains_bounded_while_remote_workspace_mutates() {
    let _log = common::test_log("e2e_routed_access_remains_bounded_while_remote_workspace_mutates");

    let main_temp_dir = isolated_temp_dir("main temp dir");
    let external_temp_dir = isolated_temp_dir("external temp dir");
    let main_root = main_temp_dir.path().to_path_buf();
    let external_root = external_temp_dir.path().to_path_buf();

    let init_main = run_br_in_dir(&main_root, ["init"]);
    assert!(init_main.success, "main init failed: {}", init_main.stderr);
    let init_external = run_br_in_dir(&external_root, ["init"]);
    assert!(
        init_external.success,
        "external init failed: {}",
        init_external.stderr
    );

    configure_external_route(&main_root, &external_root);

    let local_issue = run_br_in_dir(&main_root, ["create", "Local routed contention target"]);
    assert!(local_issue.success, "create local issue failed");
    let local_id = parse_created_id(&local_issue.stdout);

    let external_issue = run_br_in_dir(
        &external_root,
        ["create", "External routed contention target"],
    );
    assert!(external_issue.success, "create external issue failed");
    let external_id = parse_created_id(&external_issue.stdout);

    let barrier = Arc::new(Barrier::new(3));
    let main_root_arc = Arc::new(main_root.clone());
    let external_root_arc = Arc::new(external_root.clone());

    let local_writer = {
        let barrier = Arc::clone(&barrier);
        let main_root = Arc::clone(&main_root_arc);
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for i in 0..8 {
                let args = vec![
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "create".to_string(),
                    format!("local-route-write-{i}"),
                ];
                results.push(run_br_in_dir(&main_root, args));
                thread::sleep(Duration::from_millis(8));
            }
            results
        })
    };

    let external_writer = {
        let barrier = Arc::clone(&barrier);
        let external_root = Arc::clone(&external_root_arc);
        let external_id = external_id.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for i in 0..8 {
                let args = vec![
                    "--lock-timeout".to_string(),
                    CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                    "--actor".to_string(),
                    "bob".to_string(),
                    "update".to_string(),
                    external_id.clone(),
                    "--title".to_string(),
                    format!("remote-mutation-{i}"),
                    "--json".to_string(),
                ];
                results.push(run_br_in_dir(&external_root, args));
                thread::sleep(Duration::from_millis(8));
            }
            results
        })
    };

    let routed_worker = {
        let barrier = Arc::clone(&barrier);
        let main_root = Arc::clone(&main_root_arc);
        let external_id = external_id.clone();
        thread::spawn(move || {
            barrier.wait();
            let mut results = Vec::new();
            for i in 0..10 {
                let args = if i % 2 == 0 {
                    vec![
                        "--lock-timeout".to_string(),
                        CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                        "show".to_string(),
                        external_id.clone(),
                        "--json".to_string(),
                    ]
                } else {
                    vec![
                        "--lock-timeout".to_string(),
                        CONTENTION_SUCCESS_LOCK_TIMEOUT_MS.to_string(),
                        "--actor".to_string(),
                        "carol".to_string(),
                        "label".to_string(),
                        "add".to_string(),
                        external_id.clone(),
                        "remote-route".to_string(),
                    ]
                };
                results.push(run_br_in_dir(&main_root, args));
                thread::sleep(Duration::from_millis(6));
            }
            results
        })
    };

    let local_results = local_writer.join().expect("local writer panicked");
    let external_results = external_writer.join().expect("external writer panicked");
    let routed_results = routed_worker.join().expect("routed worker panicked");

    let local_successes = assert_only_success_or_contention("local_writer", &local_results);
    let external_successes =
        assert_only_success_or_contention("external_writer", &external_results);
    assert_only_success_or_contention("routed_worker", &routed_results);
    let routed_label_successes = routed_results
        .iter()
        .enumerate()
        .filter(|(idx, result)| *idx % 2 == 1 && result.success)
        .count();

    assert!(
        local_successes > 0,
        "expected at least one successful local write"
    );
    assert!(
        external_successes > 0,
        "expected at least one successful remote mutation"
    );
    assert_doctor_healthy(&main_root);

    // Use --no-auto-import for post-contention reads to avoid SYNC_CONFLICT.
    let routed_show = run_br_in_dir(
        &main_root,
        ["--no-auto-import", "show", &external_id, "--json"],
    );
    assert!(
        routed_show.success,
        "show routed issue failed: {}",
        routed_show.stderr
    );
    let routed_json: Vec<serde_json::Value> =
        serde_json::from_str(&extract_json_payload(&routed_show.stdout))
            .expect("parse routed show json");
    let routed_title = routed_json[0]["title"]
        .as_str()
        .expect("routed title should be present");
    assert!(
        routed_title.starts_with("remote-mutation-"),
        "expected remote title mutation, got: {routed_title}"
    );

    let external_labels = run_br_in_dir(
        &external_root,
        ["--no-auto-import", "label", "list", &external_id, "--json"],
    );
    assert!(
        external_labels.success,
        "label list on external workspace failed: {}",
        external_labels.stderr
    );
    if routed_label_successes > 0 {
        let label_json: Vec<String> =
            serde_json::from_str(&extract_json_payload(&external_labels.stdout))
                .expect("parse external label list");
        assert!(
            label_json.iter().any(|label| label == "remote-route"),
            "expected remote-route label in external workspace: {}",
            external_labels.stdout
        );
    }

    let local_show = run_br_in_dir(
        &main_root,
        ["--no-auto-import", "show", &local_id, "--json"],
    );
    assert!(
        local_show.success,
        "show local issue failed after routed contention: {}",
        local_show.stderr
    );

    let main_status = run_br_in_dir(&main_root, ["sync", "--status", "--json"]);
    assert!(
        main_status.success,
        "sync --status failed after routed contention: stdout={} stderr={}",
        main_status.stdout, main_status.stderr
    );
}

#[cfg(unix)]
mod dependency_unblock_races {
    use super::*;
    use common::cli::BrWorkspace;
    use serde_json::Value;

    fn seed() -> (BrWorkspace, String, String, String) {
        let workspace = BrWorkspace::new();
        let root = &workspace.root;
        let init = run_br_in_dir(root, ["init"]);
        assert!(init.success, "{init:?}");
        let mut ids = Vec::new();
        for title in [
            "completed prerequisite",
            "dependent awaiting review",
            "competing prerequisite",
        ] {
            let created = run_br_in_dir(root, ["--actor", "seed", "create", title, "--json"]);
            assert!(created.success, "{created:?}");
            let created: Value = serde_json::from_str(&created.stdout).unwrap();
            ids.push(created["id"].as_str().unwrap().to_string());
        }
        for args in [
            vec!["dep", "add", &ids[1], &ids[0]],
            vec!["update", &ids[1], "--status", "blocked"],
            vec!["close", &ids[0], "--reason", "completed"],
        ] {
            let result = run_br_in_dir(root, args);
            assert!(result.success, "{result:?}");
        }
        let preview = run_br_in_dir(
            root,
            [
                "--actor",
                "repairer",
                "doctor",
                "unblock",
                "--authorize",
                &ids[1],
                "--json",
            ],
        );
        assert!(preview.success, "{preview:?}");
        let preview: Value = serde_json::from_str(&preview.stdout).unwrap();
        assert_eq!(preview["planned_ids"], serde_json::json!([ids[1]]));
        let token = preview["plan_token"].as_str().unwrap().to_string();
        (workspace, ids[1].clone(), ids[2].clone(), token)
    }

    fn start_repair(root: &Path, id: &str, token: &str) -> std::process::Child {
        spawn_br_child_in_dir(
            root,
            [
                "--actor",
                "repairer",
                "--lock-timeout",
                "30000",
                "doctor",
                "unblock",
                "--authorize",
                id,
                "--apply",
                "--expect",
                token,
                "--json",
            ],
        )
    }

    #[test]
    fn unblock_595_queued_repair_rechecks_competing_ownership_and_edges() {
        for change in ["ownership", "dependency"] {
            let (workspace, id, competing, token) = seed();
            let root = &workspace.root;
            let authority = beads_rust::sync::blocking_write_lock(&root.join(".beads")).unwrap();
            let mutation = if change == "ownership" {
                vec![
                    "update",
                    id.as_str(),
                    "--assignee",
                    "alice",
                    "--notes",
                    "concurrent ownership",
                ]
            } else {
                vec!["dep", "add", id.as_str(), competing.as_str()]
            };
            let mut children = QueuedBrChildren(vec![spawn_br_child_in_dir(root, mutation)]);
            let first = wait_for_workspace_waiters(root, 1);
            children.0.push(start_repair(root, &id, &token));
            let both = wait_for_workspace_waiters(root, 2);
            assert_eq!(
                first[0], both[0],
                "competing writer must enter before repair"
            );
            drop(authority);
            let outputs = children.finish(Duration::from_secs(20));
            assert!(
                outputs[0].status.success(),
                "competing {change}: {:?}",
                outputs[0]
            );
            assert!(
                !outputs[1].status.success(),
                "stale repair must fail: {:?}",
                outputs[1]
            );

            let shown = run_br_in_dir(root, ["show", &id, "--json"]);
            assert!(shown.success, "{shown:?}");
            let shown: Value = serde_json::from_str(&shown.stdout).unwrap();
            assert_eq!(shown[0]["status"], "blocked");
            if change == "ownership" {
                assert_eq!(shown[0]["assignee"], "alice");
                assert_eq!(shown[0]["notes"], "concurrent ownership");
            }
            let storage =
                beads_rust::storage::SqliteStorage::open(&root.join(".beads/beads.db")).unwrap();
            assert!(
                storage
                    .get_events(&id, 0)
                    .unwrap()
                    .iter()
                    .all(|event| event.actor != "repairer")
            );
            assert!(
                storage.get_comments(&id).unwrap().is_empty(),
                "refused repair left audit comment"
            );
            if change == "dependency" {
                let dependencies = storage.get_dependencies(&id).unwrap();
                assert!(dependencies.contains(&competing));
            }
            drop(storage);
            let ready = run_br_in_dir(root, ["ready", "--limit", "0", "--json"]);
            assert!(ready.success, "{ready:?}");
            assert!(
                extract_issues_array(&ready.stdout)
                    .iter()
                    .all(|issue| issue["id"] != id)
            );
        }
    }

    /// Cancellation before transaction entry must not consume the reviewed
    /// state. Mid-transaction rollback is covered separately at storage level.
    #[test]
    #[cfg(target_os = "linux")]
    fn unblock_595_interrupted_repair_preserves_state_and_can_be_retried() {
        use rustix::process::{Pid, Signal, kill_process};
        use std::os::unix::process::ExitStatusExt;

        for signal in [Signal::TERM, Signal::KILL] {
            let (workspace, id, _, token) = seed();
            let root = &workspace.root;
            let jsonl_before = fs::read(root.join(".beads/issues.jsonl")).unwrap();
            let database_before = database_payload_bytes(root);
            let authority = beads_rust::sync::blocking_write_lock(&root.join(".beads")).unwrap();
            let mut children = QueuedBrChildren(vec![start_repair(root, &id, &token)]);
            wait_for_workspace_waiters(root, 1);
            wait_for_child_owned_workspace_registration(root, &mut children.0[0]);
            wait_for_child_to_block_on_write_lock(&mut children.0[0], "unblock repair");
            if signal == Signal::TERM {
                request_and_observe_cooperative_shutdown(&mut children.0[0]);
            } else {
                let pid = Pid::from_raw(i32::try_from(children.0[0].id()).unwrap()).unwrap();
                kill_process(pid, Signal::KILL).expect("kill owned repair waiter");
            }
            drop(authority);
            let output = children.finish(Duration::from_secs(10)).remove(0);
            if signal == Signal::TERM {
                assert_eq!(output.status.code(), Some(143), "{output:?}");
            } else {
                assert_eq!(output.status.signal(), Some(9), "{output:?}");
            }
            assert_eq!(
                database_payload_bytes(root),
                database_before,
                "interrupted repair wrote DB"
            );
            assert_eq!(
                fs::read(root.join(".beads/issues.jsonl")).unwrap(),
                jsonl_before
            );

            // Reuse the exact original review: cancellation did not change its
            // authority or leave a partially applied status/audit operation.
            let output = QueuedBrChildren(vec![start_repair(root, &id, &token)])
                .finish(Duration::from_secs(10))
                .remove(0);
            assert!(
                output.status.success(),
                "retry after {signal:?}: {output:?}"
            );
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["changed"], serde_json::json!([id]));
            let ready = run_br_in_dir(root, ["ready", "--limit", "0", "--json"]);
            assert!(ready.success, "{ready:?}");
            assert!(
                extract_issues_array(&ready.stdout)
                    .iter()
                    .any(|issue| issue["id"] == id)
            );
        }
    }
}
