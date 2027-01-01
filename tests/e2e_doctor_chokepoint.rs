//! Phase 5 — End-to-end safety harness for the `br doctor --repair`
//! chokepoint round-trip.
//!
//! These tests prove the chokepoint actually works on a real built `br`
//! binary against a real corrupted workspace:
//!
//! 1. corrupt → diagnose → `--repair` → assert healthy
//! 2. take inventory of the produced `.doctor/runs/<id>/` artifact dir
//! 3. `br doctor undo <id>` → assert the affected files restore to the
//!    chokepoint's recorded `before_hash` (the byte-identical recovery
//!    contract)
//! 4. exercise the dry-run / idempotence / capabilities / triage
//!    contracts
//!
//! Per AGENTS.md, runtime `br` code never invokes `Command::new("git")`;
//! these tests use only `assert_cmd::Command::cargo_bin("br")` and
//! `tempfile::TempDir`. The fixture workspace is created in-process via
//! `br init` (idiomatic for the rest of the e2e suite) and corrupted
//! with a `.gitignore` line that triggers the
//! `gitignore.beads_inner` detector + the `doctor.gitignore_repair`
//! fixer — currently the most thoroughly chokepoint-rewired path under
//! WP3.
//!
//! Why not a checked-in fixture: the only existing
//! `tests/fixtures/workspace_failures/*` cases route most of their
//! repair work through legacy non-chokepointed paths (DB rebuild, WAL
//! cleanup, etc.). A clean `br init` workspace plus an offending root
//! `.gitignore` isolates the WP3-rewired chokepoint flow without
//! dragging the as-yet-unmigrated repair paths into the assertion.

mod common;

use assert_cmd::Command;
use beads_rust::cli::commands::doctor_subsystems::mutate::{
    Capabilities, DbArg, MutateContext, Op, mutate,
};
use beads_rust::franken_sync::{Connection, SqliteValue};
use flate2::read::GzDecoder;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Make a fresh `br` invocation rooted at `cwd` with a hermetic env so
/// tests don't pick up the developer's shell config.
fn br_cmd(cwd: &Path) -> Command {
    let mut cmd = Command::cargo_bin("br").expect("locate br binary");
    cmd.current_dir(cwd);
    cmd.env("NO_COLOR", "1");
    cmd.env("RUST_LOG", "warn");
    cmd.env("HOME", cwd);
    // Hermetic $PATH: a developer host with two `br` installs (install
    // script + cargo install) otherwise trips the `br_path_dupes` doctor
    // warning inside every spawned doctor run (beads_rust-ozdh).
    cmd.env("PATH", common::cli::deduplicated_br_path());
    // Strip any inherited beads / bd env that might redirect storage.
    for (key, _) in std::env::vars_os() {
        let key_s = key.to_string_lossy();
        if key_s.starts_with("BD_") || key_s.starts_with("BEADS_") {
            cmd.env_remove(&key);
        }
    }
    cmd
}

/// Run `br init` in `cwd` and assert it succeeded.
fn br_init(cwd: &Path) {
    let out = br_cmd(cwd).arg("init").output().expect("br init spawned");
    assert!(
        out.status.success(),
        "br init failed: status={:?}\nstdout={}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn isolated_tempdir() -> TempDir {
    tempfile::Builder::new()
        .prefix("br-doctor-test-")
        .disable_cleanup(true)
        .tempdir_in(common::cli::isolated_temp_root())
        .expect("create retained isolated tempdir")
}

/// Make page damage authoritative without unlinking any part of its source
/// family. The retained fixture still contains the database and its sidecars.
fn checkpoint_fixture_database(db_path: &Path) {
    let conn = Connection::open(db_path.to_string_lossy().into_owned())
        .expect("open fixture database for checkpoint");
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        .expect("checkpoint fixture database");
    conn.close().expect("close checkpointed fixture database");
}

#[test]
fn repair_indexes_excludes_registered_peer_and_preserves_committed_wal() {
    let temp = isolated_tempdir();
    br_init(temp.path());
    let beads_dir = temp.path().join(".beads");
    let db_path = beads_dir.join("beads.db");
    let sentinel = "index repair must preserve this WAL-only value";
    let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
    conn.execute("PRAGMA journal_mode=WAL").unwrap();
    conn.execute("PRAGMA wal_autocheckpoint=0").unwrap();
    conn.execute(&format!(
        "INSERT INTO metadata (key, value) VALUES ('index_repair_sentinel', '{sentinel}')"
    ))
    .unwrap();
    drop(conn);
    assert!(
        !fs::read(&db_path)
            .unwrap()
            .windows(sentinel.len())
            .any(|bytes| bytes == sentinel.as_bytes())
    );
    assert!(
        fs::read(beads_dir.join("beads.db-wal"))
            .unwrap()
            .windows(sentinel.len())
            .any(|bytes| bytes == sentinel.as_bytes())
    );
    let peer = beads_rust::sync::DatabaseOpenerLease::register(&db_path).unwrap();
    let before: Vec<_> = fs::read_dir(&beads_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("beads.db")
        })
        .map(|path| {
            let bytes = fs::read(&path).unwrap();
            let permissions = fs::metadata(&path).unwrap().permissions();
            (path, bytes, permissions)
        })
        .collect();
    let refused = br_cmd(temp.path())
        .args(["doctor", "--repair-indexes", "--json"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(message.contains("sole opener"), "{message}");
    assert!(!db_path.with_extension("db.pre-repair-indexes").exists());
    for (path, bytes, permissions) in before {
        assert_eq!(fs::read(&path).unwrap(), bytes, "{}", path.display());
        assert_eq!(fs::metadata(path).unwrap().permissions(), permissions);
    }
    drop(peer);
    let repaired = br_cmd(temp.path())
        .args(["doctor", "--repair-indexes", "--json"])
        .output()
        .unwrap();
    assert!(repaired.status.success(), "{repaired:?}");
    assert!(db_path.with_extension("db.pre-repair-indexes").is_file());
    let storage = beads_rust::storage::SqliteStorage::open(&db_path).unwrap();
    assert_eq!(
        storage.get_metadata("index_repair_sentinel").unwrap(),
        Some(sentinel.to_string())
    );
}

/// Plant the `gitignore.beads_inner` failure: a root `.gitignore` whose
/// `.beads/` line shadows br's own ignore rules.
fn corrupt_root_gitignore(cwd: &Path) {
    let body = "# project\nnode_modules\n.beads/\n";
    fs::write(cwd.join(".gitignore"), body).expect("write corrupt .gitignore");
}

/// SHA-256 every regular file under `root` excluding `.doctor/` (the
/// run-artifact area is supposed to grow under `--repair`). Returns a
/// stable map of relative-path -> hex digest.
fn hash_workspace(root: &Path) -> BTreeMap<PathBuf, String> {
    let mut out = BTreeMap::new();
    walk_workspace_hashes(root, root, &mut out);
    out
}

/// Read-only invocations must preserve all paths, bytes and permissions,
/// including coordination files that a mutating repair may legitimately add.
type WorkspaceInventory = BTreeMap<PathBuf, (Option<Vec<u8>>, fs::Permissions)>;

fn complete_workspace_inventory(root: &Path) -> WorkspaceInventory {
    fn visit(dir: &Path, root: &Path, out: &mut WorkspaceInventory) {
        for entry in fs::read_dir(dir).expect("read workspace") {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).expect("inspect workspace path");
            let bytes = metadata.is_file().then(|| fs::read(&path).unwrap());
            out.insert(
                path.strip_prefix(root).unwrap().to_path_buf(),
                (bytes, metadata.permissions()),
            );
            if metadata.is_dir() {
                visit(&path, root, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    visit(root, root, &mut out);
    out
}

fn assert_complete_workspace_unchanged(root: &Path, before: &WorkspaceInventory) {
    let after = complete_workspace_inventory(root);
    let changed: Vec<_> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(
        changed.is_empty(),
        "read-only invocation changed {changed:?}"
    );
}

fn walk_workspace_hashes(dir: &Path, root: &Path, out: &mut BTreeMap<PathBuf, String>) {
    for entry in fs::read_dir(dir).expect("read_dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        // Skip the doctor artifact tree and the persistent advisory lock
        // sidecars — the locks are runtime artifacts whose existence
        // depends on whether anything has acquired workspace/DB-family
        // authority (every locking command materializes them lazily and
        // they are never removed by design; see GH #412) and are not part
        // of the workspace state we want to round-trip.
        let rel = path.strip_prefix(root).unwrap();
        if rel.starts_with(".doctor") {
            continue;
        }
        if rel.parent() == Some(Path::new(".beads")) && is_runtime_lock_sidecar_name(rel) {
            continue;
        }
        let ft = entry.file_type().expect("file_type");
        if ft.is_dir() {
            walk_workspace_hashes(&path, root, out);
        } else if ft.is_file() {
            let bytes = fs::read(&path).expect("read file");
            out.insert(rel.to_path_buf(), sha256_hex(&bytes));
        }
    }
}

/// True for the advisory lock sidecars the runtime materializes lazily on
/// first lock acquisition and intentionally never deletes: `.write.lock`,
/// `.sync.lock`, and the per-family `.br-db-write-<sha>.lock` /
/// `.br-jsonl-write-<sha>.lock` authority sidecars (GH #412).
// The runtime emits these sidecar names as fixed lowercase literals, so
// exact-case `ends_with` is the correct semantic (clippy would prefer a
// case-insensitive Path::extension() comparison).
#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn is_runtime_lock_sidecar_name(rel: &Path) -> bool {
    let Some(name) = rel.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name == ".write.lock"
        || name == ".sync.lock"
        || (name.ends_with(".lock")
            && (name.starts_with(".br-db-write-") || name.starts_with(".br-jsonl-write-")))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    beads_rust::util::hex_encode(&h.finalize())
}

/// Locate the single run-dir under `<root>/.doctor/runs/`. Panics if
/// there is not exactly one — the caller is expected to invoke
/// `--repair` exactly once.
fn single_run_dir(root: &Path) -> PathBuf {
    let runs = root.join(".doctor").join("runs");
    let entries: Vec<_> = fs::read_dir(&runs)
        .expect("read runs/")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected exactly one run-dir under {}, found {:?}",
        runs.display(),
        entries
    );
    entries.into_iter().next().unwrap()
}

/// Parse `actions.jsonl` and return one `serde_json::Value` per line.
fn read_actions(run_dir: &Path) -> Vec<Value> {
    let p = run_dir.join("actions.jsonl");
    let body = fs::read_to_string(&p).expect("read actions.jsonl");
    body.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).expect("parse jsonl line"))
        .collect()
}

/// Extract the trailing JSON object from a stdout that may have been
/// preceded by prose lines.
fn parse_trailing_json(stdout: &str) -> Value {
    // The doctor's --json variants emit a JSON object on the last
    // contentful line. Strategy: scan for the first '{' and parse from
    // there to end-of-string.
    let trimmed = stdout.trim_end();
    let start = trimmed
        .find('{')
        .unwrap_or_else(|| panic!("no JSON object in stdout: {stdout}"));
    serde_json::from_str(&trimmed[start..])
        .unwrap_or_else(|e| panic!("parse JSON failed ({e}): {}", &trimmed[start..]))
}

/// Require a named diagnostic rather than accepting a different failure as
/// evidence that the expected recovery check ran.
fn doctor_check<'a>(payload: &'a Value, name: &str) -> &'a Value {
    payload["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|check| check["name"] == name))
        .unwrap_or_else(|| panic!("doctor output omitted check {name}: {payload}"))
}

fn seed_blocked_cache_db(db_path: &Path, blocked_by: &str) {
    let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
    beads_rust::storage::schema::apply_schema(&conn).expect("apply current schema");
    conn.execute(
        "CREATE TABLE IF NOT EXISTS blocked_issues_cache (
            issue_id TEXT PRIMARY KEY,
            blocked_by TEXT NOT NULL,
            blocked_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        )",
    )
    .unwrap();
    // The canonical schema declares blocked_issues_cache.issue_id as a
    // foreign key into issues(id) and apply_schema enables enforcement on
    // this connection, so the cache row needs a real parent issue.
    conn.execute("INSERT INTO issues(id, title) VALUES ('bd-1', 'chokepoint seed issue')")
        .unwrap();
    conn.execute(&format!(
        "INSERT INTO blocked_issues_cache(issue_id, blocked_by, blocked_at) \
         VALUES ('bd-1', '{blocked_by}', '2026-05-01 00:00:00')"
    ))
    .unwrap();
    let _ = conn.close();
}

fn db_user_version(db_path: &Path) -> i64 {
    let conn = Connection::open(db_path.to_string_lossy().into_owned()).expect("open database");
    let version = conn
        .query_row("PRAGMA user_version")
        .expect("read user_version")
        .get(0)
        .and_then(fsqlite_types::SqliteValue::as_integer)
        .expect("integer user_version");
    let _ = conn.close();
    version
}

fn db_exec_context(root: &Path, run_id: &str) -> (PathBuf, MutateContext) {
    let run_dir = root.join(".doctor").join("runs").join(run_id);
    fs::create_dir_all(run_dir.join("backups")).unwrap();
    let actions_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(run_dir.join("actions.jsonl"))
        .unwrap();
    let ctx = MutateContext {
        run_id: run_id.to_string(),
        run_dir: run_dir.clone(),
        capabilities: Capabilities::for_repo(root),
        actions_file: Mutex::new(actions_file),
        fixer_id: "wp4-cache-rebuild".to_string(),
        repo_root: root.to_path_buf(),
        dry_run: false,
        start_ns: 0,
    };
    (run_dir, ctx)
}

fn mutate_cache_rebuild(ctx: &MutateContext, db_path: &Path) {
    let result_delete = mutate(
        ctx,
        db_path,
        Op::DbExec {
            sql: "DELETE FROM blocked_issues_cache".into(),
            args: vec![],
            affected_tables: vec!["blocked_issues_cache".into()],
            affected_predicate: None,
        },
    )
    .expect("DELETE via chokepoint should succeed");
    assert!(result_delete.ok);

    let result_insert = mutate(
        ctx,
        db_path,
        Op::DbExec {
            sql: "INSERT INTO blocked_issues_cache(issue_id, blocked_by, blocked_at) \
                  VALUES (?, ?, ?)"
                .into(),
            args: vec![
                DbArg::Text("bd-1".into()),
                DbArg::Text("[\"bd-2\"]".into()),
                DbArg::Text("2026-05-09 00:00:00".into()),
            ],
            affected_tables: vec!["blocked_issues_cache".into()],
            affected_predicate: None,
        },
    )
    .expect("INSERT via chokepoint should succeed");
    assert!(result_insert.ok);
}

fn single_cache_row(db_path: &Path) -> (String, String) {
    let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
    let rows = conn
        .query("SELECT issue_id, blocked_by FROM blocked_issues_cache")
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "expected exactly one cache row, got {}",
        rows.len()
    );
    let issue_id = match rows[0].get(0) {
        Some(fsqlite_types::value::SqliteValue::Text(s)) => s.to_string(),
        other => panic!("unexpected issue_id value: {other:?}"),
    };
    let blocked_by = match rows[0].get(1) {
        Some(fsqlite_types::value::SqliteValue::Text(s)) => s.to_string(),
        other => panic!("unexpected blocked_by value: {other:?}"),
    };
    let _ = conn.close();
    (issue_id, blocked_by)
}

// ---------------------------------------------------------------------------
// Test 1 — Round-trip: corrupt → repair → undo == byte-identical
// ---------------------------------------------------------------------------

/// The contract this test enforces is the chokepoint's *core* safety
/// guarantee:
///
/// 1. `--repair` records every mutation through `mutate()`, capturing a
///    verbatim backup keyed by `before_hash`.
/// 2. `undo <run-id>` restores every backed-up file to a state whose
///    SHA-256 equals the recorded `before_hash`.
/// 3. Files the chokepoint never touched stay byte-identical to what
///    they were before `--repair`.
///
/// The test is *not* asserting that the workspace is "byte-identical to
/// the corrupted state" globally, because the test fixture also
/// triggers out-of-chokepoint side effects (e.g. `.doctor/` is appended
/// to the root `.gitignore` by `create_run_dir`'s
/// `ensure_doctor_in_gitignore` helper before any chokepointed mutation
/// runs). That's a known WP3-incomplete area documented in the report.
/// What we *do* prove is the byte-exact restoration of every file the
/// chokepoint did touch — which is the actual safety contract.
#[test]
#[allow(clippy::too_many_lines)]
fn chokepoint_round_trip_gitignore() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();

    br_init(&root);
    corrupt_root_gitignore(&root);

    // Step 1: --repair
    let out = br_cmd(&root)
        .args(["doctor", "--repair", "--json"])
        .output()
        .expect("br doctor --repair spawned");
    let exit = out.status.code().unwrap_or(-1);
    assert!(
        matches!(exit, 0 | 2),
        "expected exit 0 or 2 from --repair, got {exit}\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Step 2: a single run-dir was created with all required artifacts.
    let run_dir = single_run_dir(&root);
    let report_json_path = run_dir.join("report.json");
    let actions_path = run_dir.join("actions.jsonl");
    let backups_dir = run_dir.join("backups");
    assert!(report_json_path.is_file(), "report.json missing");
    assert!(actions_path.is_file(), "actions.jsonl missing");
    assert!(backups_dir.is_dir(), "backups/ missing");
    // backups/ must be non-empty (the gitignore path was repaired).
    let backup_count = fs::read_dir(&backups_dir)
        .expect("read backups/")
        .filter_map(std::result::Result::ok)
        .count();
    assert!(backup_count >= 1, "backups/ is empty");

    // Step 3: every action.jsonl line carries the contract fields.
    let actions = read_actions(&run_dir);
    assert!(
        !actions.is_empty(),
        "actions.jsonl must have at least one entry"
    );
    for (idx, action) in actions.iter().enumerate() {
        for key in &[
            "path",
            "op",
            "before_hash",
            "after_hash",
            "started_at_ns",
            "finished_at_ns",
            "run_id",
            "fixer_id",
            "ok",
        ] {
            assert!(
                action.get(*key).is_some(),
                "actions[{idx}] missing field `{key}`: {action}"
            );
        }
        // before/after hashes are sha256:<64 hex>.
        let bh = action["before_hash"].as_str().expect("before_hash str");
        let ah = action["after_hash"].as_str().expect("after_hash str");
        assert!(bh.starts_with("sha256:") && bh.len() == 71, "bh={bh}");
        assert!(ah.starts_with("sha256:") && ah.len() == 71, "ah={ah}");
    }

    // Step 4: workspace is now healthy by br doctor's reckoning, at
    // least with respect to the gitignore.beads_inner check.
    let post_repair_doctor = br_cmd(&root)
        .args(["doctor", "--json"])
        .output()
        .expect("br doctor (read-only) spawned");
    let _post_exit = post_repair_doctor.status.code().unwrap_or(-1);
    let body = String::from_utf8_lossy(&post_repair_doctor.stdout);
    assert!(
        !body.contains("gitignore.beads_inner: Root .gitignore excludes"),
        "post-repair doctor still warns about gitignore: {body}"
    );

    // Step 5: capture post-repair state for diffing AFTER undo.
    let post_repair_hashes = hash_workspace(&root);

    // Step 6: undo by run-id.
    let run_id = run_dir
        .file_name()
        .and_then(|s| s.to_str())
        .expect("run id name")
        .to_string();
    let undo = br_cmd(&root)
        .args(["doctor", "undo", &run_id, "--json"])
        .output()
        .expect("br doctor undo spawned");
    assert!(
        undo.status.success(),
        "br doctor undo failed: {}\n{}",
        String::from_utf8_lossy(&undo.stdout),
        String::from_utf8_lossy(&undo.stderr),
    );
    let undo_envelope = parse_trailing_json(&String::from_utf8_lossy(&undo.stdout));
    assert_eq!(undo_envelope["schema_version"], "br.doctor.undo.v1");
    assert!(
        undo_envelope["restored"].as_u64().unwrap_or(0) >= 1,
        "expected at least one restored file; envelope={undo_envelope}"
    );
    assert_eq!(
        undo_envelope["failed"].as_u64().unwrap_or(99),
        0,
        "undo had failures: {undo_envelope}"
    );

    // Step 7: every backed-up file action now hashes to its recorded
    // before_hash. DbExec actions restore logical table snapshots rather
    // than byte-restoring the SQLite file; those are covered by the
    // dedicated DbExec round-trip assertions in this harness.
    let mut checked_file_restores = 0usize;
    for action in &actions {
        if action["op"].as_str() == Some("db_exec") {
            continue;
        }
        let rel = Path::new(action["path"].as_str().expect("path"));
        let bh = action["before_hash"]
            .as_str()
            .expect("before_hash")
            .strip_prefix("sha256:")
            .expect("sha256 prefix");
        let live = root.join(rel);
        assert!(
            live.exists(),
            "post-undo: {} missing; expected before_hash={bh}",
            live.display()
        );
        let bytes = fs::read(&live).expect("read post-undo file");
        let live_hex = sha256_hex(&bytes);
        assert_eq!(
            live_hex,
            bh,
            "post-undo hash mismatch for {}: live={live_hex} before_hash={bh}",
            live.display()
        );
        checked_file_restores += 1;
    }
    assert!(
        checked_file_restores > 0,
        "expected at least one byte-restored file action; actions={actions:#?}"
    );

    // Step 8: files the chokepoint did NOT touch are byte-identical to
    // their post-repair state (i.e. undo did not regress unrelated
    // files).
    let post_undo_hashes = hash_workspace(&root);
    let touched: std::collections::HashSet<PathBuf> = actions
        .iter()
        .filter_map(|a| a["path"].as_str().map(PathBuf::from))
        .collect();
    for (rel, hash) in &post_repair_hashes {
        if touched.contains(rel) {
            continue;
        }
        let after = post_undo_hashes
            .get(rel)
            .unwrap_or_else(|| panic!("post-undo missing untouched file {}", rel.display()));
        assert_eq!(
            hash,
            after,
            "untouched file {} mutated by undo",
            rel.display()
        );
    }
}

// ---------------------------------------------------------------------------
// Test 1b — Repair fails closed if no reversible run-dir can be created
// ---------------------------------------------------------------------------

#[test]
fn repair_refuses_when_run_dir_creation_fails() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    br_init(&root);
    corrupt_root_gitignore(&root);

    let gitignore = root.join(".gitignore");
    let pre_gitignore = fs::read(&gitignore).expect("read pre-repair gitignore");
    let bad_runs_root = root.join("doctor-runs-target-is-file");
    fs::write(&bad_runs_root, b"not a directory").expect("seed invalid runs override");

    let out = br_cmd(&root)
        .args(["doctor", "--repair", "--json"])
        .env("BR_DOCTOR_RUNS_DIR", &bad_runs_root)
        .output()
        .expect("br doctor --repair spawned");

    assert!(
        !out.status.success(),
        "repair must refuse when the reversible run-dir cannot be created\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("without a reversible repair session"),
        "missing fail-closed repair-session error\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(&gitignore).expect("read post-refusal gitignore"),
        pre_gitignore,
        "failed run-dir setup must not fall back to legacy .gitignore rewrite"
    );
}

// ---------------------------------------------------------------------------
// Test 2 — Dry-run writes no files
//
// A dry-run repair session only plans its run dir: no `.doctor/` tree and
// no `.doctor/` line appended to the root `.gitignore` (#583).
// ---------------------------------------------------------------------------

#[test]
fn chokepoint_dry_run_writes_no_files() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    br_init(&root);
    corrupt_root_gitignore(&root);

    let pre = complete_workspace_inventory(&root);
    let out = br_cmd(&root)
        .args(["doctor", "--repair", "--dry-run", "--json"])
        .output()
        .expect("br doctor --repair --dry-run spawned");
    assert!(
        out.status.success(),
        "dry-run should exit 0; got {:?}",
        out.status
    );

    // No run-dir should have been laid down (`hash_workspace` skips it).
    assert!(
        !root.join(".doctor").exists(),
        "dry-run created {}",
        root.join(".doctor").display()
    );

    let preview: Value = serde_json::from_slice(&out.stdout).expect("repair plan JSON");
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["repaired"], false);
    assert!(
        preview["candidate_repairs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|candidate| candidate["id"] == "doctor.gitignore_repair"),
        "the nonmutating preview must still explain the selected repair: {preview}"
    );
    assert_complete_workspace_unchanged(&root, &pre);
}

/// #583: on a healthy workspace with no root `.gitignore`, the dry run used
/// to create one (`.doctor/`) plus an empty run dir.
#[test]
fn chokepoint_dry_run_on_healthy_workspace_creates_no_gitignore() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    br_init(&root);
    assert!(
        !root.join(".gitignore").exists(),
        "fixture starts without one"
    );

    let pre = complete_workspace_inventory(&root);
    let out = br_cmd(&root)
        .args(["doctor", "--repair", "--dry-run"])
        .output()
        .expect("br doctor --repair --dry-run spawned");
    assert!(
        out.status.success(),
        "dry-run should exit 0; got {:?}\nstdout={}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        !root.join(".gitignore").exists(),
        "dry-run created .gitignore"
    );
    assert!(!root.join(".doctor").exists(), "dry-run created .doctor/");
    assert_complete_workspace_unchanged(&root, &pre);
}

#[test]
fn doctor_dependency_readiness_matches_configured_group_and_preserves_ready_blocked() {
    let temp = isolated_tempdir();
    let root = temp.path();
    br_init(root);
    let checked = |args: &[&str]| {
        let output = br_cmd(root).args(args).output().unwrap();
        assert!(output.status.success(), "br {args:?}: {output:?}");
        output
    };
    let create = |title: &str| {
        let output = checked(&["create", title, "--json"]);
        let issue: Value = serde_json::from_slice(&output.stdout).unwrap();
        issue["id"].as_str().unwrap().to_string()
    };
    let blocker = create("Completed prerequisite");
    let open = create("Open outside the ready group");
    let rework = create("Custom ready status");
    let blocked = create("Blocked explicitly included in ready group");
    for id in [&open, &rework, &blocked] {
        checked(&["dep", "add", id, &blocker]);
    }
    checked(&["close", &blocker]);
    checked(&["update", &rework, "--status", "rework"]);
    checked(&["update", &blocked, "--status", "blocked"]);
    fs::write(
        root.join(".beads/policy.yaml"),
        "workflow:\n  strict: true\n  statuses: [open, blocked, rework, closed]\n  status_groups:\n    ready: [rework, blocked]\n",
    )
    .unwrap();

    let ready = checked(&["ready", "--json"]);
    let ready: Value = serde_json::from_slice(&ready.stdout).unwrap();
    let ready = ready.as_array().unwrap();
    assert_eq!(ready.len(), 2, "{ready:?}");
    for id in [&rework, &blocked] {
        assert!(ready.iter().any(|issue| issue["id"] == id.as_str()));
    }
    let doctor = br_cmd(root).args(["doctor", "--json"]).output().unwrap();
    assert!(
        doctor.status.success() || doctor.status.code() == Some(1),
        "{doctor:?}"
    );
    let doctor: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let classification = doctor_check(&doctor, "dep.fully_unblocked_open");
    assert_eq!(classification["status"], "ok", "{classification}");
    assert_eq!(
        classification["details"]["stale_blocked"],
        serde_json::json!([])
    );
    for id in [&rework, &blocked] {
        assert!(
            classification["details"]["ready"]
                .as_array()
                .unwrap()
                .iter()
                .any(|ready_id| ready_id == id.as_str())
        );
    }
    assert_eq!(classification["details"]["excluded"][0]["id"], open);

    let plan = checked(&[
        "doctor",
        "unblock",
        &blocked,
        "--authorize",
        &blocked,
        "--json",
    ]);
    let plan: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan["planned_ids"], serde_json::json!([]));
    assert_eq!(plan["candidates"][0]["reason"], "already_ready_status");
    let applied = checked(&[
        "doctor",
        "unblock",
        &blocked,
        "--authorize",
        &blocked,
        "--apply",
        "--expect",
        plan["plan_token"].as_str().unwrap(),
        "--json",
    ]);
    let applied: Value = serde_json::from_slice(&applied.stdout).unwrap();
    assert_eq!(applied["changed"], serde_json::json!([]));
    let shown = checked(&["show", &blocked, "--json"]);
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(shown[0]["status"], "blocked");
}

#[test]
fn doctor_unblock_recovers_preserved_proof_after_parent_removal_policy_refusal() {
    let temp = isolated_tempdir();
    let root = temp.path();
    br_init(root);
    let checked = |args: &[&str]| {
        let output = br_cmd(root)
            .args(["--actor", "repair-operator"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "br {args:?}: {output:?}");
        output
    };
    let json = |args: &[&str]| -> Value {
        serde_json::from_slice(&checked(args).stdout).expect("command JSON")
    };
    let create = |title: &str| {
        json(&["create", title, "--json"])["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let gate = create("Live parent prerequisite");
    let parent = create("Parent carrying the only prerequisite");
    let child = create("Child with dependency-only inherited hold");
    checked(&["dep", "add", &parent, &gate]);
    checked(&["update", &child, "--parent", &parent]);
    checked(&[
        "update",
        &child,
        "--status",
        "blocked",
        "--blocked-by-dependencies",
    ]);

    let policy = root.join(".beads/policy.yaml");
    fs::write(
        &policy,
        "workflow:\n  strict: true\n  statuses: [open, blocked, closed]\n  transitions:\n    blocked: []\n",
    )
    .unwrap();
    // Removing this relation changes the child's own revision and removes
    // its only gate. The refused automatic release must renew the original
    // dependency-only proof without inventing operator authorization.
    checked(&["update", &child, "--parent", ""]);
    assert_eq!(json(&["show", &child, "--json"])[0]["status"], "blocked");
    assert_eq!(json(&["show", &gate, "--json"])[0]["status"], "open");
    let refused = json(&["doctor", "unblock", &child, "--json"]);
    assert_eq!(refused["planned_ids"], serde_json::json!([]));
    assert_eq!(refused["candidates"][0]["reason"], "workflow_policy");
    assert_eq!(refused["candidates"][0]["provenance"], "dependency_only");

    fs::write(
        &policy,
        "workflow:\n  strict: true\n  statuses: [open, blocked, closed]\n  transitions:\n    blocked: [open]\n",
    )
    .unwrap();
    let before_preview = complete_workspace_inventory(root);
    let plan = json(&["doctor", "unblock", &child, "--dry-run", "--json"]);
    assert_complete_workspace_unchanged(root, &before_preview);
    assert_eq!(plan["planned_ids"], serde_json::json!([child]));
    assert_eq!(plan["candidates"][0]["provenance"], "dependency_only");
    assert_eq!(plan["candidates"][0]["to_status"], "open");
    let applied = json(&[
        "doctor",
        "unblock",
        &child,
        "--apply",
        "--expect",
        plan["plan_token"].as_str().unwrap(),
        "--json",
    ]);
    assert_eq!(applied["plan_token"], plan["plan_token"]);
    assert_eq!(applied["changed"], serde_json::json!([child]));
    assert_eq!(json(&["show", &child, "--json"])[0]["status"], "open");
    let ready = json(&["ready", "--limit", "0", "--json"]);
    assert!(
        ready
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["id"] == child)
    );
}

#[test]
fn doctor_repair_previews_do_not_create_a_missing_database_or_lock_files() {
    let tmp = isolated_tempdir();
    let root = tmp.path();
    let beads_dir = root.join(".beads");
    fs::create_dir_all(&beads_dir).unwrap();
    fs::write(beads_dir.join("config.yaml"), "issue_prefix: preview\n").unwrap();
    fs::write(beads_dir.join("issues.jsonl"), "").unwrap();
    let nested = root.join("project/nested");
    fs::create_dir_all(&nested).unwrap();
    let before = complete_workspace_inventory(root);
    for repair_flag in ["--repair", "--repair-indexes"] {
        let output = br_cmd(&nested)
            .args([
                "doctor",
                repair_flag,
                "--dry-run",
                "--json",
                "--no-auto-import",
                "--no-auto-flush",
            ])
            .env("BR_DISABLE_READ_ONLY_FAST_OPEN", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{repair_flag}: {output:?}");
        let plan: Value = serde_json::from_slice(&output.stdout).expect("preview JSON");
        assert_eq!(plan["dry_run"], true, "{plan}");
        assert_eq!(plan["repaired"], false, "{plan}");
        assert_complete_workspace_unchanged(root, &before);
        assert!(!beads_dir.join("beads.db").exists());
        assert!(!root.join(".doctor").exists());
    }
}

#[test]
fn doctor_reads_and_repair_previews_preserve_the_complete_legacy_workspace() {
    let tmp = isolated_tempdir();
    let root = tmp.path();
    let beads_dir = root.join(".beads");
    fs::create_dir_all(&beads_dir).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/schema_migration");
    let mut db = Vec::new();
    GzDecoder::new(fs::File::open(fixtures.join("schema4_v0127_clean.db.gz")).unwrap())
        .read_to_end(&mut db)
        .unwrap();
    fs::write(beads_dir.join("beads.db"), db).unwrap();
    fs::copy(
        fixtures.join("schema4_v0127.issues.jsonl"),
        beads_dir.join("issues.jsonl"),
    )
    .unwrap();
    fs::write(beads_dir.join("config.yaml"), "issue_prefix: leg\n").unwrap();
    let nested = root.join("project/nested");
    fs::create_dir_all(&nested).unwrap();
    let before = complete_workspace_inventory(root);
    for mut args in [
        vec!["doctor", "--json"],
        vec!["doctor", "--quick", "--json"],
        vec!["doctor", "--robot-triage", "--json"],
        vec!["doctor", "health", "--json"],
        vec!["doctor", "--repair", "--dry-run", "--json"],
        vec!["doctor", "--repair-indexes", "--dry-run", "--json"],
    ] {
        args.extend(["--no-auto-import", "--no-auto-flush"]);
        let output = br_cmd(&nested)
            .args(&args)
            .env("BR_DISABLE_READ_ONLY_FAST_OPEN", "1")
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{args:?}: invalid JSON ({error}): {output:?}"));
        if args.contains(&"--dry-run") {
            assert!(output.status.success(), "{args:?}: {output:?}");
            assert_eq!(report["dry_run"], true, "{report}");
            assert_eq!(report["repaired"], false, "{report}");
        }
        assert_complete_workspace_unchanged(root, &before);
        assert!(!beads_dir.join(".br_recovery").exists());
        assert!(!root.join(".doctor").exists());
    }
}

#[test]
fn doctor_repair_preview_preserves_only_and_skip_selection() {
    let tmp = isolated_tempdir();
    let root = tmp.path();
    br_init(root);
    corrupt_root_gitignore(root);
    let before = complete_workspace_inventory(root);
    for (filter, should_plan) in [("--only", true), ("--skip", false)] {
        let output = br_cmd(root)
            .args([
                "doctor",
                "--repair",
                "--dry-run",
                filter,
                "fm-configs-gitignore-leaking-beads",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{filter}: {output:?}");
        let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
        let candidates = plan["candidate_repairs"].as_array().unwrap();
        assert_eq!(
            candidates
                .iter()
                .any(|candidate| candidate["id"] == "doctor.gitignore_repair"),
            should_plan,
            "{filter}: {plan}"
        );
        if should_plan {
            assert!(
                candidates.iter().all(|candidate| candidate["filter_ids"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|id| id == "fm-configs-gitignore-leaking-beads")),
                "{plan}"
            );
        }
        assert_complete_workspace_unchanged(root, &before);
    }
}

// ---------------------------------------------------------------------------
// Test 3 — Idempotence: second --repair is a no-op
// ---------------------------------------------------------------------------

#[test]
fn chokepoint_idempotence() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    br_init(&root);
    corrupt_root_gitignore(&root);

    // First repair: must do at least one action.
    let out1 = br_cmd(&root)
        .args(["doctor", "--repair", "--json"])
        .output()
        .expect("repair 1 spawned");
    let exit1 = out1.status.code().unwrap_or(-1);
    assert!(
        matches!(exit1, 0 | 2),
        "repair 1 unexpected exit {exit1}\nstderr={}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let runs_root = root.join(".doctor").join("runs");
    let mut run_dirs: Vec<PathBuf> = fs::read_dir(&runs_root)
        .expect("read runs/")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    run_dirs.sort();
    assert_eq!(run_dirs.len(), 1, "repair 1 must produce exactly one run");
    let actions_1 = read_actions(&run_dirs[0]);
    assert!(
        !actions_1.is_empty(),
        "repair 1 should have recorded actions"
    );

    // Second repair: the run_id includes ISO seconds, so we sleep just
    // over a second to force a distinct id. (The chokepoint's
    // create_run_dir already handles same-second collisions via the
    // sha-of-pid prefix, but we still want to assert we get a new
    // directory rather than a re-entered existing one.)
    std::thread::sleep(std::time::Duration::from_millis(1100));

    let out2 = br_cmd(&root)
        .args(["doctor", "--repair", "--json"])
        .output()
        .expect("repair 2 spawned");
    let exit2 = out2.status.code().unwrap_or(-1);
    assert!(
        matches!(exit2, 0 | 2),
        "repair 2 unexpected exit {exit2}\nstderr={}",
        String::from_utf8_lossy(&out2.stderr)
    );

    let mut run_dirs_2: Vec<PathBuf> = fs::read_dir(&runs_root)
        .expect("read runs/ 2")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    run_dirs_2.sort();
    assert_eq!(
        run_dirs_2.len(),
        2,
        "repair 2 should produce a second run-dir; got {run_dirs_2:?}"
    );
    let new_run = run_dirs_2
        .iter()
        .find(|d| !run_dirs.contains(d))
        .expect("new run dir");
    let actions_2 = read_actions(new_run);
    assert!(
        actions_2.is_empty(),
        "repair 2 should have recorded zero actions (already healthy); got {actions_2:?}"
    );
}

// ---------------------------------------------------------------------------
// Test 4 — `undo latest` resolves and marks report.json
// ---------------------------------------------------------------------------

#[test]
fn chokepoint_undo_latest_resolves() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    br_init(&root);
    corrupt_root_gitignore(&root);

    let out = br_cmd(&root)
        .args(["doctor", "--repair", "--json"])
        .output()
        .expect("repair spawned");
    let exit = out.status.code().unwrap_or(-1);
    assert!(matches!(exit, 0 | 2), "unexpected repair exit {exit}");
    let run_dir = single_run_dir(&root);

    let undo = br_cmd(&root)
        .args(["doctor", "undo", "latest", "--json"])
        .output()
        .expect("undo latest spawned");
    assert!(
        undo.status.success(),
        "undo latest failed: stdout={} stderr={}",
        String::from_utf8_lossy(&undo.stdout),
        String::from_utf8_lossy(&undo.stderr)
    );
    let envelope = parse_trailing_json(&String::from_utf8_lossy(&undo.stdout));
    assert_eq!(envelope["schema_version"], "br.doctor.undo.v1");
    assert_eq!(envelope["dry_run"], false);

    // The original run's report.json carries an `undone_at` timestamp
    // marker after `mark_report_undone` runs.
    let report_path = run_dir.join("report.json");
    let report_body = fs::read_to_string(&report_path).expect("read report.json");
    let report: Value = serde_json::from_str(&report_body)
        .unwrap_or_else(|e| panic!("parse report.json ({e}): {report_body}"));
    assert!(
        report.get("undone_at").and_then(Value::as_str).is_some(),
        "report.json should be marked with `undone_at` timestamp; got {report}"
    );
}

// ---------------------------------------------------------------------------
// Test 5 — `capabilities` envelope conforms to br.doctor.capabilities.v1
// ---------------------------------------------------------------------------

#[test]
fn chokepoint_capabilities_envelope_v1() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    // capabilities is repo-independent; we just need a cwd.

    let out = br_cmd(&root)
        .args(["doctor", "capabilities", "--format", "json"])
        .output()
        .expect("capabilities spawned");
    assert!(
        out.status.success(),
        "capabilities should always exit 0; got {:?}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let env = parse_trailing_json(&stdout);

    assert_eq!(env["schema_version"], "br.doctor.capabilities.v1");
    assert_eq!(env["contract_version"], "1");
    assert!(
        env["doctor_version"].is_string(),
        "doctor_version missing: {env}"
    );

    let exit_codes = env["exit_codes"]
        .as_array()
        .unwrap_or_else(|| panic!("exit_codes not an array: {env}"));
    assert!(
        exit_codes.len() >= 11,
        "expected ≥11 exit codes; got {} ({:?})",
        exit_codes.len(),
        exit_codes
    );

    let scopes = env["write_scopes"].as_array().expect("write_scopes array");
    assert!(
        scopes.iter().any(|v| v == ".beads/"),
        ".beads/ missing from write_scopes: {scopes:?}"
    );
    assert!(
        scopes.iter().any(|v| v == ".doctor/"),
        ".doctor/ missing from write_scopes: {scopes:?}"
    );

    let env_vars = env["env_vars"].as_array().expect("env_vars array");
    assert!(
        env_vars.iter().any(|v| v == "BR_DOCTOR_RUNS_DIR"),
        "BR_DOCTOR_RUNS_DIR missing from env_vars: {env_vars:?}"
    );
}

// ---------------------------------------------------------------------------
// Test 6 — `--robot-triage` envelope conforms to br.doctor.triage.v1
// ---------------------------------------------------------------------------

#[test]
fn chokepoint_robot_triage_envelope_v1() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    br_init(&root);

    let out = br_cmd(&root)
        .args(["doctor", "--robot-triage", "--json"])
        .output()
        .expect("robot-triage spawned");
    let exit = out.status.code().unwrap_or(-1);
    // A freshly initialized workspace should remain triage-operable. A verbose
    // ambient RUST_LOG may still produce an advisory finding.
    assert!(
        matches!(exit, 0 | 1),
        "unexpected triage exit {exit}; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let env = parse_trailing_json(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(env["schema_version"], "br.doctor.triage.v1");

    for key in &[
        "summary",
        "findings",
        "actions_planned",
        "recommended_command",
        "capabilities_url",
        "robot_docs_command",
        "quick_ref",
    ] {
        assert!(
            env.get(*key).is_some(),
            "triage envelope missing `{key}`: {env}"
        );
    }
    assert!(env["findings"].is_array(), "findings not array");
    assert!(
        env["actions_planned"].is_array(),
        "actions_planned not array"
    );
    let qr = &env["quick_ref"];
    for k in &["healthy", "warn", "error"] {
        assert!(
            qr[*k].is_u64(),
            "quick_ref.{k} missing or non-numeric: {qr}"
        );
    }
    assert_eq!(
        env["capabilities_url"],
        "br doctor capabilities --format json"
    );
    assert_eq!(env["robot_docs_command"], "br doctor robot-docs");
}

// ---------------------------------------------------------------------------
// Test 7 — WP4 chokepoint round-trip for `Op::DbExec`
//
// Drives the chokepoint directly (instead of the CLI) because:
//   - The legacy `repair_*` paths still bypass the chokepoint for DB
//     work in WP4; CLI-level invocations of `--repair` route the cache
//     rebuild through the non-chokepointed code, so a CLI test would
//     not exercise the new `Op::DbExec` path.
//   - The chokepoint is published as `pub` from the `mutate` module; a
//     direct integration test pins down the contract end-to-end
//     (capabilities advertises it; mutate() executes it; backups land
//     in `<run-dir>/backups/db/`; actions.jsonl records the op).
//
// The companion `chokepoint_db_exec_undo_replay` test below exercises
// the reverse path: `doctor undo` reads those JSON snapshots and
// restores the table state in reverse action order.
// ---------------------------------------------------------------------------

#[test]
#[allow(clippy::too_many_lines)]
fn chokepoint_db_exec_round_trip() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    let beads_dir = root.join(".beads");
    fs::create_dir_all(&beads_dir).expect("mkdir .beads");
    let db_path = beads_dir.join("beads.db");

    // Build a minimal DB with the cache table and intentionally-corrupt
    // contents (a row whose blocked_by is wrong on purpose).
    seed_blocked_cache_db(&db_path, "[\"WRONG\"]");

    // Build a chokepoint context rooted at `root`.
    let run_id = "wp4-db-exec-roundtrip";
    let (run_dir, ctx) = db_exec_context(&root, run_id);
    let actions_path = run_dir.join("actions.jsonl");

    // Forward path: rebuild the cache via DELETE + INSERT inside the
    // chokepoint. We do TWO DbExec ops because fsqlite's executor only
    // accepts one statement per call.
    mutate_cache_rebuild(&ctx, &db_path);

    // The cache now has the corrected row.
    let (_issue_id, blocked_by) = single_cache_row(&db_path);
    assert_eq!(blocked_by, "[\"bd-2\"]");

    // actions.jsonl: two `db_exec` lines, each with the snapshot
    // fingerprint we configured.
    let log = fs::read_to_string(&actions_path).expect("read actions.jsonl");
    let lines: Vec<&str> = log.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
        lines.len(),
        2,
        "expected exactly two action lines; got {lines:?}"
    );
    for raw in &lines {
        let v: Value = serde_json::from_str(raw).expect("parse action line");
        assert_eq!(v["op"], "db_exec");
        assert_eq!(v["fixer_id"], "wp4-cache-rebuild");
        assert_eq!(v["affected_tables"], "blocked_issues_cache");
        assert!(v["before_hash"].as_str().unwrap().starts_with("sha256:"));
        assert!(v["after_hash"].as_str().unwrap().starts_with("sha256:"));
        let db_snapshots = v["db_snapshots"]
            .as_array()
            .expect("db_snapshots should be an array");
        assert_eq!(db_snapshots.len(), 1);
        let snapshot_path = root.join(
            db_snapshots[0]
                .as_str()
                .expect("db_snapshots entry should be a path"),
        );
        assert!(
            snapshot_path.is_file(),
            "recorded snapshot path should exist: {}",
            snapshot_path.display()
        );
    }

    // Snapshots: both DbExec calls get their own JSON snapshot, and
    // one captures the pre-DELETE state (blocked_by="[\"WRONG\"]").
    let snap_dir = run_dir.join("backups/db");
    let snap_files: Vec<PathBuf> = fs::read_dir(&snap_dir)
        .expect("read backups/db")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    assert_eq!(
        snap_files.len(),
        2,
        "expected one snapshot per DbExec call under {}",
        snap_dir.display()
    );

    let mut found_pre_delete = false;
    for snap in &snap_files {
        let body = fs::read_to_string(snap).unwrap();
        let v: Value = serde_json::from_str(&body).expect("snapshot is JSON");
        assert_eq!(v["table"], "blocked_issues_cache");
        assert_eq!(v["schema_version"], "br.doctor.db_snapshot.v1");
        let rows = v["rows"].as_array().expect("rows array");
        if rows.iter().any(|r| {
            r.get("issue_id").and_then(Value::as_str) == Some("bd-1")
                && r.get("blocked_by").and_then(Value::as_str) == Some("[\"WRONG\"]")
        }) {
            found_pre_delete = true;
        }
    }
    assert!(
        found_pre_delete,
        "expected a snapshot capturing the pre-DELETE corrupt row; got {snap_files:?}"
    );
}

// ---------------------------------------------------------------------------
// Test 8 — undo of `Op::DbExec` re-inserts JSON snapshots
//
// Drives the same DELETE+INSERT shape Test 7 uses to PROVE the forward
// path; then invokes `br doctor undo <run-id>` and asserts the cache
// table is byte-equivalent to the pre-DELETE state (the corrupt row
// reappears, the corrected row is gone). This proves the chokepoint
// round-trip works for DB ops, not just file ops.
// ---------------------------------------------------------------------------

#[test]
fn chokepoint_db_exec_undo_replay() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    let beads_dir = root.join(".beads");
    fs::create_dir_all(&beads_dir).expect("mkdir .beads");
    let db_path = beads_dir.join("beads.db");

    // Build the DB with a corrupt cache row.
    seed_blocked_cache_db(&db_path, "[\"WRONG\"]");

    // Build a chokepoint context rooted at `root`.
    let run_id = "wp4-db-exec-undo-replay";
    let (_run_dir, ctx) = db_exec_context(&root, run_id);

    // Forward: DELETE then INSERT a corrected row (mirroring Test 7).
    mutate_cache_rebuild(&ctx, &db_path);

    // Sanity: post-forward DB has the corrected row, not the corrupt one.
    let (_issue_id, blocked_by) = single_cache_row(&db_path);
    assert_eq!(blocked_by, "[\"bd-2\"]");

    // Drop the actions file so the chokepoint flushes to disk and the
    // undo path can re-open it for read.
    drop(ctx);

    // Now invoke `br doctor undo <run-id>` against the workspace.
    let bin_path = env!("CARGO_BIN_EXE_br");
    let output = std::process::Command::new(bin_path)
        .args(["doctor", "undo", run_id, "--json"])
        .current_dir(&root)
        .env("RUST_LOG", "error")
        .env("BR_NO_AUTOFLUSH", "1")
        .env("PATH", common::cli::deduplicated_br_path())
        .output()
        .expect("invoke br doctor undo");
    assert!(
        output.status.success(),
        "br doctor undo failed: status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    // The undo replays actions in REVERSE: the INSERT action's
    // snapshot (empty pre-INSERT state) is replayed first, leaving an
    // empty table; then the DELETE action's snapshot (containing the
    // pre-DELETE corrupt row) is replayed, restoring it. Net effect:
    // only the original corrupt row is present.
    let (issue_id, blocked_by) = single_cache_row(&db_path);
    assert_eq!(issue_id, "bd-1");
    assert_eq!(
        blocked_by, "[\"WRONG\"]",
        "expected the pre-DELETE corrupt row to be restored"
    );
}

// ---------------------------------------------------------------------------
// Test 9 (round-3 fresh-eyes follow-through, bead `beads_rust-sexc`):
// `br doctor --repair` must serialize against concurrent mutating br
// invocations via the workspace `.beads/.write.lock`. The detection
// surface is the structured `ConcurrencyLost` exit code (5) from
// `doctor_subsystems::exit_codes`, NOT the generic `BeadsError::Config`
// (1) used pre-fix.
//
// We hold the lock from THIS test process by opening
// `.beads/.write.lock` and `try_lock()`-ing the resulting `File`. That
// installs the same advisory exclusive lock `blocking_write_lock_with_timeout`
// installs, but from a different process than the subordinate `br`
// child we then spawn — proving the cross-process serialization
// contract from the bead.
// ---------------------------------------------------------------------------

#[test]
fn chokepoint_repair_acquires_workspace_lock() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();

    // Init a real workspace so .beads/.write.lock has a parent that
    // exists and metadata.json is in place. Without `br init` the
    // doctor short-circuits with "missing .beads directory" and exits
    // BEFORE the lock guard runs, which is not the contention path we
    // want to test.
    br_init(&root);

    let beads_dir = root.join(".beads");
    let lock_path = beads_dir.join(".write.lock");

    // Hold the workspace write lock from the test process. The br
    // child below sees this as "another process holds the lock" and
    // must refuse with exit code 5.
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open .write.lock");
    lock_file
        .try_lock()
        .expect("test should be uncontended at this point");

    // Use a tiny lock_timeout so the child gives up quickly instead of
    // burning the default 30s timeout per the env's setting.
    let bin_path = env!("CARGO_BIN_EXE_br");
    let output = std::process::Command::new(bin_path)
        .args(["--lock-timeout", "200", "doctor", "--repair", "--json"])
        .current_dir(&root)
        .env("RUST_LOG", "error")
        .env("BR_NO_AUTOFLUSH", "1")
        .env("PATH", common::cli::deduplicated_br_path())
        .env_remove("BD_DB")
        .env_remove("BEADS_DB")
        .output()
        .expect("invoke br doctor --repair");

    // Exit code must be the structured ConcurrencyLost (5), per the
    // doctor_subsystems::exit_codes contract.
    let code = output.status.code();
    assert_eq!(
        code,
        Some(5),
        "expected exit 5 ConcurrencyLost; got {:?}\nstdout={}\nstderr={}",
        code,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // The refusal envelope must mention the .write.lock path so agent
    // scripts can match on it. JSON callers should also see
    // code=concurrency_lost / exit_code=5 explicitly.
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains(".write.lock"),
        "refusal output should mention .write.lock: {combined}"
    );
    assert!(
        combined.contains("concurrency_lost")
            || combined.contains("ConcurrencyLost")
            || combined.contains("Refusing --repair"),
        "refusal output should be recognizable: {combined}"
    );

    // Sanity: release the lock and prove the SUT was never blocked
    // permanently — a second invocation after we drop the guard should
    // either succeed (exit 0) or report normal findings (exit 1), but
    // never repeat the ConcurrencyLost refusal.
    drop(lock_file);
    let output2 = std::process::Command::new(bin_path)
        .args(["--lock-timeout", "5000", "doctor", "--repair", "--json"])
        .current_dir(&root)
        .env("RUST_LOG", "error")
        .env("BR_NO_AUTOFLUSH", "1")
        .env("PATH", common::cli::deduplicated_br_path())
        .env_remove("BD_DB")
        .env_remove("BEADS_DB")
        .output()
        .expect("invoke br doctor --repair (post-release)");
    assert_ne!(
        output2.status.code(),
        Some(5),
        "post-release --repair must not still report ConcurrencyLost; status={:?} stderr={}",
        output2.status,
        String::from_utf8_lossy(&output2.stderr)
    );
}

// ---------------------------------------------------------------------------
// A preview observes a stable source through private snapshots without
// acquiring writer authority. Applying the same repair still must refuse
// promptly when another process holds that authority.
// ---------------------------------------------------------------------------

#[test]
fn chokepoint_repair_preview_keeps_reads_separate_from_writer_authority() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    br_init(&root);

    let beads_dir = root.join(".beads");
    let lock_path = beads_dir.join(".write.lock");

    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open .write.lock");
    lock_file
        .try_lock()
        .expect("test should be uncontended at this point");

    let before = complete_workspace_inventory(&root);
    for repair_flag in ["--repair", "--repair-indexes"] {
        let preview = br_cmd(&root)
            .args([
                "doctor",
                repair_flag,
                "--dry-run",
                "--json",
                "--lock-timeout",
                "50",
            ])
            .output()
            .unwrap();
        assert!(preview.status.success(), "{repair_flag}: {preview:?}");
        let plan: Value = serde_json::from_slice(&preview.stdout).unwrap();
        assert_eq!(plan["dry_run"], true, "{plan}");
        assert_complete_workspace_unchanged(&root, &before);
    }
    for repair_flag in ["--repair", "--repair-indexes"] {
        let apply = br_cmd(&root)
            .args(["doctor", repair_flag, "--json", "--lock-timeout", "50"])
            .output()
            .unwrap();
        assert_eq!(apply.status.code(), Some(5), "{repair_flag}: {apply:?}");
    }

    drop(lock_file);
}

/// Round-5 fresh-eyes follow-through (`beads_rust-73ux`):
/// `refuse_gates::run_all` must run BEFORE any fixer / `mutate()` call
/// in the `--repair` flow. Plant a DB whose on-disk
/// `PRAGMA user_version` is higher than the binary's
/// `CURRENT_SCHEMA_VERSION` and assert `br doctor --repair` exits 4
/// (`RefusedUnsafe`) with a structured envelope that names the
/// `schema_version_downgrade` gate. Pure-precondition: workspace must
/// remain unchanged on refusal.
#[test]
fn chokepoint_refuse_gate_blocks_downgrade() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();

    // Real init so .beads/.write.lock + metadata.json + a real DB
    // (with a real, lower user_version) all exist.
    br_init(&root);

    let db_path = root.join(".beads").join("beads.db");
    assert!(
        db_path.is_file(),
        "br init must produce {}",
        db_path.display()
    );

    // Patch bytes 60-63 of the SQLite header (big-endian
    // `user_version`) to a value far above any plausible
    // CURRENT_SCHEMA_VERSION the binary supports. This is the same
    // surface refuse_gates::header_user_version reads, so the gate
    // must observe the planted version regardless of any cached PRAGMA.
    let bumped: u32 = 9_999;
    {
        use std::io::{Read, Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&db_path)
            .expect("open beads.db for header patch");
        // Sanity: confirm we are looking at a real SQLite file.
        let mut magic = [0_u8; 16];
        f.read_exact(&mut magic).expect("read sqlite magic");
        assert_eq!(
            &magic, b"SQLite format 3\0",
            "test fixture is not a SQLite file: {magic:?}"
        );
        f.seek(SeekFrom::Start(60)).expect("seek to user_version");
        f.write_all(&bumped.to_be_bytes())
            .expect("patch user_version");
        f.sync_data().expect("fsync patched header");
    }

    // Hash the workspace AFTER the header patch so the pre-state
    // reflects what the doctor will actually observe. Any change
    // post-refusal is then attributable to the gate not honoring its
    // pure-read contract.
    let pre_state = hash_workspace(&root);

    // Drive `br doctor --repair --json` and capture exit + stdout.
    let bin_path = env!("CARGO_BIN_EXE_br");
    let output = std::process::Command::new(bin_path)
        .args(["doctor", "--repair", "--json"])
        .current_dir(&root)
        .env("RUST_LOG", "error")
        .env("BR_NO_AUTOFLUSH", "1")
        .env("PATH", common::cli::deduplicated_br_path())
        .env_remove("BD_DB")
        .env_remove("BEADS_DB")
        .output()
        .expect("invoke br doctor --repair");

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    assert_eq!(
        output.status.code(),
        Some(4),
        "expected exit 4 RefusedUnsafe; got {:?}\nstdout={stdout}\nstderr={stderr}",
        output.status.code()
    );

    // Parse the JSON envelope and confirm it carries the structured
    // refusal contract.
    let parsed = parse_trailing_json(&stdout);
    assert_eq!(parsed["ok"], Value::Bool(false));
    assert_eq!(parsed["exit_code"], Value::from(4));
    assert_eq!(parsed["code"], Value::String("refused_unsafe".into()));
    assert_eq!(
        parsed["gate"],
        Value::String("schema_version_downgrade".into()),
        "envelope must name the gate; full payload={parsed}"
    );
    assert_eq!(
        parsed["evidence"]["gate"],
        Value::String("schema_version_downgrade".into())
    );
    assert_eq!(
        parsed["evidence"]["db_schema_version"],
        Value::from(bumped),
        "evidence must echo the planted schema version"
    );
    let message = parsed["message"]
        .as_str()
        .expect("envelope must include a human message");
    assert!(
        message.contains("schema_version"),
        "refusal message should mention schema_version: {message}"
    );

    // The gate is pure-read; the workspace must be byte-identical to
    // the pre-refusal state. (The refuse_gates path predates run-dir
    // creation, so there is no `.doctor/runs/<id>/` artifact to
    // exclude — any change at all is a contract violation.)
    let post_state = hash_workspace(&root);
    assert_eq!(
        pre_state, post_state,
        "refused --repair must leave the workspace untouched"
    );
}

/// `br doctor --repair-indexes` is narrower than `--repair`, but it still
/// mutates SQLite index b-trees. It must therefore honor the same WP1
/// refuse-unsafe gates before snapshotting or running REINDEX.
#[test]
fn chokepoint_repair_indexes_refuse_gate_blocks_downgrade() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();

    br_init(&root);

    let db_path = root.join(".beads").join("beads.db");
    assert!(
        db_path.is_file(),
        "br init must produce {}",
        db_path.display()
    );

    let bumped: u32 = 9_999;
    {
        use std::io::{Read, Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&db_path)
            .expect("open beads.db for header patch");
        let mut magic = [0_u8; 16];
        f.read_exact(&mut magic).expect("read sqlite magic");
        assert_eq!(
            &magic, b"SQLite format 3\0",
            "test fixture is not a SQLite file: {magic:?}"
        );
        f.seek(SeekFrom::Start(60)).expect("seek to user_version");
        f.write_all(&bumped.to_be_bytes())
            .expect("patch user_version");
        f.sync_data().expect("fsync patched header");
    }

    let pre_state = hash_workspace(&root);

    let bin_path = env!("CARGO_BIN_EXE_br");
    let output = std::process::Command::new(bin_path)
        .args(["doctor", "--repair-indexes", "--json"])
        .current_dir(&root)
        .env("RUST_LOG", "error")
        .env("BR_NO_AUTOFLUSH", "1")
        .env("PATH", common::cli::deduplicated_br_path())
        .env_remove("BD_DB")
        .env_remove("BEADS_DB")
        .output()
        .expect("invoke br doctor --repair-indexes");

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    assert_eq!(
        output.status.code(),
        Some(4),
        "expected exit 4 RefusedUnsafe; got {:?}\nstdout={stdout}\nstderr={stderr}",
        output.status.code()
    );

    let parsed = parse_trailing_json(&stdout);
    assert_eq!(parsed["ok"], Value::Bool(false));
    assert_eq!(parsed["exit_code"], Value::from(4));
    assert_eq!(parsed["code"], Value::String("refused_unsafe".into()));
    assert_eq!(
        parsed["gate"],
        Value::String("schema_version_downgrade".into()),
        "envelope must name the gate; full payload={parsed}"
    );
    assert_eq!(
        parsed["evidence"]["db_schema_version"],
        Value::from(bumped),
        "evidence must echo the planted schema version"
    );

    let post_state = hash_workspace(&root);
    assert_eq!(
        pre_state, post_state,
        "refused --repair-indexes must leave the workspace untouched"
    );
}

// ---------------------------------------------------------------------------
// Test 11 (Phase-10 cold-prober follow-through, bead `beads_rust-s7nx`):
// `br doctor` (flat, no --repair) in a directory that does not contain a
// `.beads/` workspace must exit with code 66 (`no_input`) per the
// documented exit-code dictionary — NOT exit 0 or 1. The companion
// `br doctor health` already handles this case cleanly; this test
// asserts the flat path agrees.
// ---------------------------------------------------------------------------

#[test]
fn chokepoint_doctor_in_non_beads_dir_exits_no_input() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    // Intentionally NO `br init` — this dir has no `.beads/`.
    assert!(!root.join(".beads").exists());

    let bin_path = env!("CARGO_BIN_EXE_br");
    let output = std::process::Command::new(bin_path)
        .args(["doctor", "--json"])
        .current_dir(&root)
        .env("RUST_LOG", "error")
        .env("BR_NO_AUTOFLUSH", "1")
        .env("PATH", common::cli::deduplicated_br_path())
        .env_remove("BD_DB")
        .env_remove("BEADS_DB")
        .output()
        .expect("invoke br doctor");

    assert_eq!(
        output.status.code(),
        Some(66),
        "expected exit 66 (no_input); got {:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

// ---------------------------------------------------------------------------
// Test 12 (bead `beads_rust-8fud`): remaining legacy DB repair paths
// (VACUUM, REINDEX, blocked-cache rebuild, and JSONL rebuild) route through the
// chokepoint's `record_legacy_op` helper, so any disk mutation under
// those fixers must produce a `legacy_op` line in `actions.jsonl` with
// a `fixer_id` that names the legacy fn AND a verbatim backup under
// `<run-dir>/backups/<rel-path>` whose SHA-256 matches the recorded
// `before_hash`.
//
// We exercise page corruption because it forces a DB-family rewrite, either
// through VACUUM when the database can still open or through the broader JSONL
// rebuild fallback. Both must preserve the same audit and backup contract.
// ---------------------------------------------------------------------------
#[test]
#[allow(clippy::too_many_lines)]
fn legacy_op_audit_for_page_corruption_repair() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    br_init(&root);

    // Seed at least one row so the DB has user pages to corrupt.
    let seed = br_cmd(&root)
        .args([
            "create",
            "--title",
            "page corrupt seed",
            "--description",
            "rebuild me",
            "--priority",
            "2",
            "--no-auto-flush",
        ])
        .output()
        .expect("br create spawned");
    assert!(
        seed.status.success(),
        "br create failed: stdout={} stderr={}",
        String::from_utf8_lossy(&seed.stdout),
        String::from_utf8_lossy(&seed.stderr)
    );
    let flush = br_cmd(&root)
        .args(["sync", "--flush-only"])
        .output()
        .expect("br sync spawned");
    assert!(flush.status.success(), "br sync --flush-only failed");

    // Force any WAL contents into the main DB before we corrupt the page,
    // otherwise the corrupted page may be masked by an uncheckpointed
    // overlay.
    let db_path = root.join(".beads").join("beads.db");
    checkpoint_fixture_database(&db_path);

    // Overwrite a non-header page so `PRAGMA integrity_check` reports
    // page-level corruption (a trigger for `repair_via_vacuum` or, if the
    // damaged database cannot open, the JSONL rebuild fallback).
    {
        use std::io::{Seek, SeekFrom, Write};

        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .open(&db_path)
            .expect("open db rw");
        let junk = vec![0xffu8; 200];
        f.seek(SeekFrom::Start(4096))
            .expect("seek to page-2 corruption offset");
        f.write_all(&junk).expect("corrupt page-2");
    }

    // Capture the pre-repair SHA-256 so we can compare it to the backup.
    let pre_repair_db_bytes = fs::read(&db_path).expect("read corrupted db");
    let pre_repair_db_hash = sha256_hex(&pre_repair_db_bytes);

    // Run `br doctor --repair --json`. We don't assert exit 0 because
    // page-malformed corruption may still surface non-fatal warnings.
    let out = br_cmd(&root)
        .args(["doctor", "--repair", "--json"])
        .output()
        .expect("br doctor --repair spawned");
    let exit = out.status.code().unwrap_or(-1);
    assert!(
        matches!(exit, 0..=2),
        "expected exit 0/1/2 from --repair, got {exit}\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let run_dir = single_run_dir(&root);
    let actions = read_actions(&run_dir);

    // There must be at least one `legacy_op` action whose `fixer_id`
    // names one of the remaining legacy DB fixers.
    let legacy_actions: Vec<&Value> = actions
        .iter()
        .filter(|a| a["op"].as_str() == Some("legacy_op"))
        .collect();
    assert!(
        !legacy_actions.is_empty(),
        "expected at least one `legacy_op` audit line for the corrupted-page repair flow; got actions={actions:#?}"
    );

    let allowed_fixers: std::collections::HashSet<&str> = [
        "repair_via_vacuum",
        "repair_partial_indexes",
        "repair_recoverable_db_state",
        "doctor.jsonl_rebuild",
    ]
    .into_iter()
    .collect();
    for action in &legacy_actions {
        let fid = action["fixer_id"].as_str().expect("fixer_id str");
        assert!(
            allowed_fixers.contains(fid),
            "unexpected legacy_op fixer_id={fid}; allowed={allowed_fixers:?}"
        );
        // Every legacy_op line must carry the chokepoint's stable
        // contract fields.
        for key in &[
            "path",
            "before_hash",
            "after_hash",
            "started_at_ns",
            "finished_at_ns",
            "run_id",
            "ok",
        ] {
            assert!(
                action.get(*key).is_some(),
                "legacy_op action missing field `{key}`: {action}"
            );
        }
    }

    // At least one of the legacy_op lines targets `.beads/beads.db`;
    // its verbatim backup must exist under `<run-dir>/backups/` AND its
    // bytes must hash to the captured pre-VACUUM SHA-256. This proves
    // the chokepoint took the snapshot BEFORE the legacy fixer rewrote
    // the file.
    let db_action = legacy_actions
        .iter()
        .find(|a| a["path"].as_str() == Some(".beads/beads.db"))
        .unwrap_or_else(|| {
            panic!(
                "no legacy_op line targeting .beads/beads.db; got legacy_actions={legacy_actions:#?}"
            )
        });
    let recorded_before = db_action["before_hash"]
        .as_str()
        .expect("before_hash str")
        .trim_start_matches("sha256:");
    assert_eq!(
        recorded_before, pre_repair_db_hash,
        "before_hash on legacy_op line does not match pre-repair DB SHA-256"
    );

    let backup_path = run_dir.join("backups").join(".beads").join("beads.db");
    assert!(
        backup_path.is_file(),
        "verbatim backup missing at {}",
        backup_path.display()
    );
    let backup_bytes = fs::read(&backup_path).expect("read backup");
    let backup_hash = sha256_hex(&backup_bytes);
    assert_eq!(
        backup_hash,
        pre_repair_db_hash,
        "backup bytes at {} do not match pre-repair DB SHA-256",
        backup_path.display()
    );

    // Run `br doctor undo` and verify it does not fault on legacy_op
    // entries. The byte-exact post-repair restoration may not match
    // the pre-repair file (DB-family rewrites change page-level bytes), but
    // undo must not surface as a hard failure for the legacy_op rows.
    let run_id = run_dir
        .file_name()
        .and_then(|s| s.to_str())
        .expect("run id name")
        .to_string();
    let undo = br_cmd(&root)
        .args(["doctor", "undo", &run_id, "--json"])
        .output()
        .expect("br doctor undo spawned");
    assert!(
        undo.status.success(),
        "br doctor undo failed: stdout={} stderr={}",
        String::from_utf8_lossy(&undo.stdout),
        String::from_utf8_lossy(&undo.stderr)
    );
}

// ---------------------------------------------------------------------------
// GitHub #394 — dirty unflushed issues must survive recovery rebuilds.
//
// Reproduction shape from the report: one issue flushed to JSONL, a second
// created with `--no-auto-flush` (dirty, DB-only), then the main DB gets
// page-level corruption. Both implicit rebuild families — `doctor --repair`'s
// JSONL rebuild and the startup auto-recovery probe — replay only the JSONL,
// so before the fix the DB-only issue vanished silently while the repair
// reported `repaired:true, verified:true`.
// ---------------------------------------------------------------------------

/// Seed the #394 workspace: `flushed fine` in DB+JSONL, `db-only issue`
/// dirty in the DB only, then corrupt page 2 of the checkpointed DB.
/// Returns the dirty issue's id.
fn seed_dirty_issue_and_corrupt_db(root: &Path) -> String {
    br_init(root);

    let flushed = br_cmd(root)
        .args(["create", "--title", "flushed fine", "--priority", "2"])
        .output()
        .expect("br create spawned");
    assert!(flushed.status.success(), "br create (flushed) failed");
    let flush = br_cmd(root)
        .args(["sync", "--flush-only"])
        .output()
        .expect("br sync spawned");
    assert!(flush.status.success(), "br sync --flush-only failed");

    let dirty = br_cmd(root)
        .args([
            "create",
            "--title",
            "db-only issue",
            "--priority",
            "2",
            "--no-auto-flush",
        ])
        .output()
        .expect("br create spawned");
    assert!(dirty.status.success(), "br create (dirty) failed");

    let list = br_cmd(root)
        .args(["list", "--json"])
        .output()
        .expect("br list spawned");
    assert!(list.status.success(), "br list --json failed");
    let listed = parse_trailing_json(&String::from_utf8_lossy(&list.stdout));
    let dirty_id = listed["issues"]
        .as_array()
        .expect("issues array")
        .iter()
        .find(|issue| issue["title"] == "db-only issue")
        .and_then(|issue| issue["id"].as_str())
        .expect("dirty issue id")
        .to_string();

    // Checkpoint the complete family so an uncheckpointed overlay cannot
    // mask the damaged page, and retain every fixture sidecar for inspection.
    let db_path = root.join(".beads").join("beads.db");
    checkpoint_fixture_database(&db_path);
    {
        use std::os::unix::fs::FileExt;
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&db_path)
            .expect("open db rw");
        let junk = vec![0xffu8; 200];
        f.write_at(&junk, 4096).expect("corrupt page-2");
    }

    dirty_id
}

#[test]
fn repair_rebuild_preserves_dirty_unflushed_issue() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    let dirty_id = seed_dirty_issue_and_corrupt_db(&root);

    let out = br_cmd(&root)
        .args(["doctor", "--repair", "--json"])
        .output()
        .expect("br doctor --repair spawned");
    assert!(
        out.status.success(),
        "br doctor --repair must verify after preserving the dirty issue: \
         stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let repair = parse_trailing_json(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(repair["repaired"], true, "repair payload: {repair}");
    assert_eq!(repair["verified"], true, "repair payload: {repair}");
    assert_eq!(
        repair["database_verified"], true,
        "repair payload: {repair}"
    );
    assert_eq!(
        repair["preservation_verified"], true,
        "repair payload: {repair}"
    );
    assert_eq!(repair["recovery_audit"]["outcome"], "verified", "{repair}");
    assert_eq!(repair["dirty_preservation_warnings"], serde_json::json!([]));
    assert!(repair["recovery_failure_marker"].is_null(), "{repair}");
    assert_eq!(
        repair["preserved_dirty_issues"], 1,
        "repair payload: {repair}"
    );
    assert!(
        repair["preserved_dirty_issue_ids"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == dirty_id.as_str())),
        "repair payload must name the preserved issue id {dirty_id}: {repair}"
    );

    // The preserved issue is alive in the rebuilt store...
    let show = br_cmd(&root)
        .args(["show", &dirty_id, "--json"])
        .output()
        .expect("br show spawned");
    assert!(
        show.status.success(),
        "preserved issue {dirty_id} vanished across --repair: stderr={}",
        String::from_utf8_lossy(&show.stderr)
    );

    // ...still marked dirty, and the next flush exports it to the JSONL.
    let status = br_cmd(&root)
        .args(["sync", "--status", "--json"])
        .output()
        .expect("br sync --status spawned");
    let status_json = parse_trailing_json(&String::from_utf8_lossy(&status.stdout));
    assert_eq!(
        status_json["dirty_count"], 1,
        "preserved issue must be re-marked dirty: {status_json}"
    );
    let flush = br_cmd(&root)
        .args(["sync", "--flush-only"])
        .output()
        .expect("br sync spawned");
    assert!(flush.status.success(), "post-repair flush failed");
    let jsonl =
        fs::read_to_string(root.join(".beads").join("issues.jsonl")).expect("read issues.jsonl");
    assert!(
        jsonl.contains("db-only issue"),
        "flush after repair must export the preserved issue; jsonl:\n{jsonl}"
    );
    let retry = br_cmd(&root)
        .args(["doctor", "--repair", "--json"])
        .output()
        .expect("repeat lossless repair");
    assert!(
        retry.status.success(),
        "lossless repair must remain repeatable: {retry:?}"
    );
    let repeated: Value =
        serde_json::from_slice(&retry.stdout).expect("one repeated repair result");
    assert_ne!(
        repeated["recovery_audit"]["outcome"], "refused",
        "{repeated}"
    );
}

#[test]
fn read_refuses_corruption_until_explicit_repair_preserves_dirty_unflushed_issue() {
    // GH #585: an ordinary read must never rebuild a corrupt database.
    // The explicitly requested repair still preserves the #394 dirty issue.
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    let dirty_id = seed_dirty_issue_and_corrupt_db(&root);
    let before = hash_workspace(&root);

    // `seed_dirty_issue_and_corrupt_db` corrupts page 2 (`sqlite_autoindex_issues_1`)
    // while leaving the `issues` table (page 3) intact so explicit repair can
    // still salvage the dirty row. Neither an ordinary scan (`br list`) nor a
    // primary-key lookup that hits the corrupted page (`br show <dirty_id>`)
    // may rebuild or mutate the workspace.
    let scan = br_cmd(&root)
        .args(["list", "--json"])
        .output()
        .expect("br list spawned");
    assert!(
        scan.status.success(),
        "list scan should stay observational: {scan:?}"
    );
    assert_eq!(hash_workspace(&root), before);
    assert!(!root.join(".beads/.br_recovery").exists());

    let refused = br_cmd(&root)
        .args(["show", &dirty_id, "--json"])
        .output()
        .expect("br show spawned");
    assert!(
        !refused.status.success(),
        "a read hitting corrupt storage must refuse without rebuilding: {refused:?}"
    );
    let error = parse_trailing_json(&String::from_utf8_lossy(&refused.stdout));
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty())
    );
    assert_eq!(hash_workspace(&root), before);
    assert!(!root.join(".beads/.br_recovery").exists());

    let repair = br_cmd(&root)
        .args(["doctor", "--repair", "--json"])
        .output()
        .expect("explicit repair spawned");
    assert!(
        repair.status.success(),
        "explicit repair failed: {repair:?}"
    );
    let repaired = parse_trailing_json(&String::from_utf8_lossy(&repair.stdout));
    assert_eq!(repaired["preservation_verified"], true, "{repaired}");

    let list = br_cmd(&root)
        .args(["list", "--json"])
        .output()
        .expect("br list after repair spawned");
    assert!(
        list.status.success(),
        "br list after explicit repair failed: {list:?}"
    );
    let listed = parse_trailing_json(&String::from_utf8_lossy(&list.stdout));
    let titles: Vec<&str> = listed["issues"]
        .as_array()
        .expect("issues array")
        .iter()
        .filter_map(|issue| issue["title"].as_str())
        .collect();
    assert!(
        titles.contains(&"db-only issue"),
        "dirty issue {dirty_id} lost across explicit repair; titles: {titles:?}"
    );
    assert!(titles.contains(&"flushed fine"), "titles: {titles:?}");

    let status = br_cmd(&root)
        .args(["sync", "--status", "--json"])
        .output()
        .expect("br sync --status spawned");
    let status_json = parse_trailing_json(&String::from_utf8_lossy(&status.stdout));
    assert_eq!(
        status_json["dirty_count"], 1,
        "preserved issue must stay dirty for the next flush: {status_json}"
    );
}

// GitHub #539 / beads_rust-utbzw: a mutating command may recover only after
// establishing that all unflushed issue state can be carried across. GH #585
// additionally prohibits recovery during observational reads. Keep the
// original fixtures and each command's logs, including on success.
struct StartupRecoveryFixture {
    root: PathBuf,
    issue_id: String,
    dependency_id: String,
    tombstone_id: String,
    db_only_id: String,
    jsonl: Vec<u8>,
}

fn startup_fixture_run(root: &Path, args: &[&str], label: &str) -> std::process::Output {
    let mut cmd = br_cmd(root);
    for key in [
        "BR_DISABLE_READ_ONLY_FAST_OPEN",
        "BR_OUTPUT_FORMAT",
        "TOON_DEFAULT_FORMAT",
        "TOON_STATS",
    ] {
        cmd.env_remove(key);
    }
    // Release builds ordinarily suppress tracing warnings. Every assertion
    // below must hold at that filter, including the plain-text diagnostic.
    cmd.env("RUST_LOG", "error");
    let started = std::time::Instant::now();
    let out = cmd
        .args(args)
        .output()
        .expect("run retained recovery fixture");
    let log = serde_json::json!({
        "root": root,
        "args": args,
        "exit": out.status.code(),
        "duration_ms": started.elapsed().as_millis(),
        "stdout": String::from_utf8_lossy(&out.stdout),
        "stderr": String::from_utf8_lossy(&out.stderr),
    });
    let logs = root.join("logs");
    fs::create_dir_all(&logs).expect("retained fixture logs");
    fs::write(
        logs.join(format!("{label}.json")),
        serde_json::to_vec_pretty(&log).expect("serialize fixture log"),
    )
    .expect("retain fixture command log");
    eprintln!("{log}");
    out
}

fn startup_fixture_succeeds(root: &Path, args: &[&str], label: &str) -> Value {
    let out = startup_fixture_run(root, args, label);
    assert!(out.status.success(), "fixture command {args:?}: {out:?}");
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|err| panic!("whole stdout must be one JSON value: {err}; {out:?}"))
}

/// #553: reconstruction is useful, but incomplete preservation is not a win.
/// Parse the entire stream, pin the process status and audit, and inspect the
/// durable evidence used to refuse an accidental second repair.
fn assert_partial_rebuild(root: &Path, out: &std::process::Output) -> Value {
    assert_partial_preservation_repair(root, out, &[])
}

fn copy_startup_fixture_tree(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create retained fixture copy");
    for entry in fs::read_dir(source).expect("read fixture tree") {
        let entry = entry.expect("fixture tree entry");
        let target = destination.join(entry.file_name());
        let kind = entry.file_type().expect("fixture entry type");
        if kind.is_dir() {
            copy_startup_fixture_tree(&entry.path(), &target);
        } else {
            assert!(kind.is_file(), "unexpected fixture entry: {entry:?}");
            fs::copy(entry.path(), target).expect("retain fixture file");
        }
    }
}

impl StartupRecoveryFixture {
    fn new(label: &str) -> Self {
        let root = tempfile::Builder::new()
            .prefix(&format!("br-startup-recovery-539-{label}-"))
            .disable_cleanup(true)
            .tempdir_in(common::cli::isolated_temp_root())
            .expect("create retained startup recovery fixture")
            .keep();
        startup_fixture_succeeds(&root, &["init", "--prefix", "recovery", "--json"], "init");
        let create = |title: &str, label: &str| {
            startup_fixture_succeeds(&root, &["create", title, "--json"], label)["id"]
                .as_str()
                .expect("created issue id")
                .to_string()
        };
        let issue_id = create("flushed title", "create_issue");
        let dependency_id = create("dependency target", "create_dependency");
        let tombstone_id = create("local deletion", "create_tombstone");
        startup_fixture_succeeds(
            &root,
            &["comments", "add", &issue_id, "flushed comment", "--json"],
            "flushed_comment",
        );
        startup_fixture_succeeds(&root, &["sync", "--flush-only", "--json"], "flush");
        let jsonl = fs::read(root.join(".beads/issues.jsonl")).expect("flushed JSONL");
        for (args, label) in [
            (
                vec!["update", &issue_id, "--title", "unflushed local title"],
                "unflushed_title",
            ),
            (
                vec!["comments", "add", &issue_id, "unflushed comment"],
                "unflushed_comment",
            ),
            (
                vec!["label", "add", &issue_id, "unflushed-label"],
                "unflushed_label",
            ),
            (
                vec!["dep", "add", &issue_id, &dependency_id],
                "unflushed_dependency",
            ),
            (
                vec!["delete", &tombstone_id, "--force"],
                "unflushed_tombstone",
            ),
        ] {
            let mut args = args;
            args.extend(["--no-auto-flush", "--no-auto-import", "--json"]);
            startup_fixture_succeeds(&root, &args, label);
        }
        let db_only_id = startup_fixture_succeeds(
            &root,
            &["create", "db-only issue", "--no-auto-flush", "--json"],
            "create_db_only",
        )["id"]
            .as_str()
            .expect("db-only issue id")
            .to_string();
        assert_eq!(fs::read(root.join(".beads/issues.jsonl")).unwrap(), jsonl);
        assert!(
            !jsonl
                .windows(db_only_id.len())
                .any(|bytes| bytes == db_only_id.as_bytes()),
            "DB-only issue must be absent from the recovery source"
        );
        checkpoint_fixture_database(&root.join(".beads/beads.db"));
        let previous = root.join(".beads/.br_recovery/previous-run");
        fs::create_dir_all(&previous).expect("previous recovery directory");
        fs::write(
            previous.join("beads.db"),
            b"retained previous recovery evidence",
        )
        .expect("previous recovery evidence");
        copy_startup_fixture_tree(
            &root.join(".beads"),
            &root.join("source-before-damage/.beads"),
        );
        Self {
            root,
            issue_id,
            dependency_id,
            tombstone_id,
            db_only_id,
            jsonl,
        }
    }

    fn add_recoverable_anomaly(&self) {
        let conn = Connection::open(
            self.root
                .join(".beads/beads.db")
                .to_string_lossy()
                .into_owned(),
        )
        .expect("open fixture database");
        conn.execute("INSERT INTO config (key, value) VALUES ('issue_prefix', 'duplicate')")
            .expect("seed duplicate config key");
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            .expect("checkpoint anomaly");
        conn.close().expect("close anomaly fixture");
    }

    fn damage_issue_timestamp(&self, id: &str) {
        self.add_recoverable_anomaly();
        let conn = Connection::open(
            self.root
                .join(".beads/beads.db")
                .to_string_lossy()
                .into_owned(),
        )
        .expect("open fixture for row damage");
        conn.execute_with_params(
            "UPDATE issues SET created_at = 'damaged timestamp' WHERE id = ?1",
            &[fsqlite_types::SqliteValue::from(id)],
        )
        .expect("seed unreadable issue timestamp");
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            .expect("checkpoint row damage");
        conn.close().expect("close row-damaged fixture");
    }

    fn damage_table_page(&self, table: &str) {
        self.add_recoverable_anomaly();
        let db_path = self.root.join(".beads/beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned())
            .expect("open fixture for page location");
        let integer = |row: beads_rust::franken_sync::Row| {
            row.get(0)
                .and_then(fsqlite_types::SqliteValue::as_integer)
                .and_then(|value| u64::try_from(value).ok())
                .expect("positive page metadata")
        };
        let root_page = integer(
            conn.query_row_with_params(
                "SELECT rootpage FROM sqlite_master WHERE type = 'table' AND name = ?1",
                &[fsqlite_types::SqliteValue::from(table)],
            )
            .expect("locate table root"),
        );
        let page_size = integer(conn.query_row("PRAGMA page_size").expect("read page size"));
        assert!(
            root_page > 1,
            "damage must leave the database header intact"
        );
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            .expect("checkpoint page fixture");
        conn.close().expect("close before page damage");
        damage_startup_fixture_bytes(&db_path, (root_page - 1) * page_size, &[0xff; 8]);
    }
}

fn damage_startup_fixture_bytes(db_path: &Path, offset: u64, bytes: &[u8]) {
    use std::io::{Seek, SeekFrom, Write};
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(db_path)
        .expect("open fixture for damage");
    file.seek(SeekFrom::Start(offset))
        .expect("seek fixture damage offset");
    file.write_all(bytes)
        .expect("damage selected fixture bytes");
    file.sync_all().expect("persist fixture damage");
}

struct StartupRecoveryBefore {
    family: BTreeMap<PathBuf, Vec<u8>>,
    #[cfg(unix)]
    database_metadata: Option<fs::Metadata>,
    recovery_hashes: BTreeMap<PathBuf, String>,
}

impl StartupRecoveryBefore {
    fn capture(fixture: &StartupRecoveryFixture) -> Self {
        let beads = fixture.root.join(".beads");
        // This is a CLI-ready copy for independent replay and paired timing.
        copy_startup_fixture_tree(&beads, &fixture.root.join("before/.beads"));
        let family = fs::read_dir(&beads)
            .expect("inventory database family")
            .map(|entry| entry.expect("database family entry"))
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("beads.db"))
            .map(|entry| {
                let path = entry.path();
                let bytes = fs::read(&path).expect("read retained family member");
                (path, bytes)
            })
            .collect();
        Self {
            family,
            #[cfg(unix)]
            database_metadata: fs::metadata(beads.join("beads.db")).ok(),
            recovery_hashes: hash_workspace(&beads.join(".br_recovery")),
        }
    }

    fn assert_refusal_retained_sources(&self, fixture: &StartupRecoveryFixture) {
        let beads = fixture.root.join(".beads");
        let mut current_committed_family = BTreeMap::new();
        for name in ["beads.db", "beads.db-wal", "beads.db-journal"] {
            let path = beads.join(name);
            match fs::read(&path) {
                Ok(bytes) => {
                    current_committed_family.insert(path, bytes);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("cannot inspect {}: {error}", path.display()),
            }
        }
        let original_committed_family: BTreeMap<_, _> = self
            .family
            .iter()
            .filter(|(path, _)| {
                path.file_name().is_some_and(|name| {
                    name == "beads.db" || name == "beads.db-wal" || name == "beads.db-journal"
                })
            })
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect();
        assert_eq!(
            current_committed_family, original_committed_family,
            "refusal created, removed, or changed a data-bearing database-family member"
        );
        for (path, bytes) in &self.family {
            assert!(
                path.is_file(),
                "original family member was moved or removed: {}",
                path.display()
            );
            // The engine may update its derived SHM read-lock state merely
            // by opening the family. Committed source bytes must not change.
            if path.file_name().is_some_and(|name| {
                name == "beads.db" || name == "beads.db-wal" || name == "beads.db-journal"
            }) {
                assert_eq!(
                    fs::read(path).unwrap(),
                    *bytes,
                    "source changed: {}",
                    path.display()
                );
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            match &self.database_metadata {
                Some(before) => {
                    let after =
                        fs::metadata(beads.join("beads.db")).expect("retained database metadata");
                    assert_eq!(
                        (after.dev(), after.ino()),
                        (before.dev(), before.ino()),
                        "refusal must not install a replacement database"
                    );
                }
                None => assert!(
                    !beads.join("beads.db").exists(),
                    "refusal must not install a missing database"
                ),
            }
        }
        assert_eq!(
            hash_workspace(&beads.join(".br_recovery")),
            self.recovery_hashes,
            "refusal must retain previous recovery artifacts without creating a new rebuild backup"
        );
        assert_eq!(fs::read(beads.join("issues.jsonl")).unwrap(), fixture.jsonl);
    }

    fn assert_repair_retained_sources(&self, fixture: &StartupRecoveryFixture) {
        let beads = fixture.root.join(".beads");
        let recovery = beads.join(".br_recovery");
        for (relative, expected) in &self.recovery_hashes {
            assert_eq!(
                sha256_hex(&fs::read(recovery.join(relative)).expect("previous recovery evidence")),
                *expected,
                "repair changed retained evidence {}",
                relative.display()
            );
        }
        let mut retained = hash_workspace(&recovery);
        retained.extend(hash_workspace(&fixture.root.join(".doctor/runs")));
        for (path, bytes) in &self.family {
            if !path.file_name().is_some_and(|name| {
                name == "beads.db" || name == "beads.db-wal" || name == "beads.db-journal"
            }) {
                continue;
            }
            let original = sha256_hex(bytes);
            assert!(
                retained.values().any(|hash| hash == &original),
                "repair must retain original data-bearing bytes from {}",
                path.display()
            );
        }
        assert_eq!(
            fs::read(beads.join("issues.jsonl")).unwrap(),
            fixture.jsonl,
            "repair must not rewrite its JSONL recovery source"
        );
    }
}

/// GitHub #553: a usable replacement database is not evidence that every
/// unflushed change survived. Pin the CLI verdict, durable receipt and audit
/// together, including the single-document JSON failure contract.
fn assert_partial_preservation_repair(
    root: &Path,
    out: &std::process::Output,
    expected_details: &[&str],
) -> Value {
    assert_eq!(
        out.status.code(),
        Some(2),
        "incomplete preservation must exit FixPartial: {out:?}"
    );
    let repair: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|err| panic!("repair stdout must be one JSON value: {err}; {out:?}"));
    assert_eq!(
        repair["repaired"], true,
        "database must still rebuild: {repair}"
    );
    assert_eq!(repair["database_verified"], true, "{repair}");
    assert_eq!(repair["preservation_verified"], false, "{repair}");
    assert_eq!(repair["verified"], false, "{repair}");
    assert_eq!(repair["ok"], false, "{repair}");
    assert_eq!(repair["post_repair"]["ok"], false, "{repair}");
    assert_eq!(
        repair["post_repair"]["workspace_health"], "unsafe",
        "{repair}"
    );
    assert_eq!(
        repair["post_repair"]["reliability_audit"]["health"], "unsafe",
        "{repair}"
    );
    assert!(
        repair["post_repair"]["reliability_audit"]["anomalies"]
            .as_array()
            .expect("post-repair anomaly audit")
            .iter()
            .any(|anomaly| anomaly["code"] == "preservation_unverified"),
        "{repair}"
    );
    let preservation = doctor_check(&repair["post_repair"], "db.recovery_preservation");
    assert_eq!(preservation["status"], "error", "{repair}");
    for field in [
        "dirty_preservation_warnings",
        "history_preservation_warnings",
    ] {
        assert_eq!(preservation["details"][field], repair[field], "{repair}");
    }
    assert_eq!(repair["exit_code"], 2, "{repair}");
    assert_eq!(repair["code"], "fix_partial", "{repair}");
    assert_eq!(
        repair["recovery_audit"]["action"], "jsonl_rebuild",
        "{repair}"
    );
    assert_eq!(
        repair["recovery_audit"]["outcome"], "verification_failed",
        "{repair}"
    );
    let warnings = [
        "dirty_preservation_warnings",
        "history_preservation_warnings",
    ]
    .map(|field| {
        repair[field]
            .as_array()
            .expect("structured preservation warnings")
    });
    assert!(
        warnings
            .into_iter()
            .flatten()
            .any(|warning| warning.as_str().is_some_and(|message| {
                expected_details
                    .iter()
                    .all(|detail| message.contains(detail))
            })),
        "expected preservation details {expected_details:?}: {repair}"
    );
    let marker = Path::new(
        repair["recovery_failure_marker"]
            .as_str()
            .expect("partial repair must identify its retained evidence marker"),
    );
    assert!(
        marker.starts_with(root.join(".beads/.br_recovery")),
        "{repair}"
    );
    let receipt: Value =
        serde_json::from_slice(&fs::read(marker).expect("retained failure marker"))
            .expect("valid failure marker JSON");
    assert_eq!(receipt["outcome"], "verification_failed", "{receipt}");
    assert_eq!(receipt["preservation_verified"], false, "{receipt}");
    assert_eq!(receipt["workspace_health"], "unsafe", "{receipt}");
    assert_eq!(
        receipt["dirty_preservation_warnings"], repair["dirty_preservation_warnings"],
        "durable evidence must retain the exact unflushed-state warning: {receipt}"
    );
    assert_eq!(
        receipt["history_preservation_warnings"], repair["history_preservation_warnings"],
        "durable evidence must retain the exact history warning: {receipt}"
    );
    repair
}

fn assert_observational_storage_error(
    error: &Value,
    fixture: &StartupRecoveryFixture,
    value_diagnostic: Option<&str>,
) {
    let code = error["error"]["code"]
        .as_str()
        .expect("structured storage error code");
    let message = error["error"]["message"]
        .as_str()
        .expect("storage diagnostic");
    if message.contains("Read-only storage open refused") {
        assert!(
            matches!(
                code,
                "DATABASE_ERROR"
                    | "CONFIG_ERROR"
                    | "DATABASE_NOT_FOUND"
                    | "IO_ERROR"
                    | "SYNC_CONFLICT"
            ),
            "{error}"
        );
        assert!(
            message.contains(&fixture.root.join(".beads/beads.db").display().to_string()),
            "{message}"
        );
        assert!(
            message.contains("writable recovery and schema changes")
                && message.contains("br doctor --json"),
            "{message}"
        );
    } else if code == "CONFIG_ERROR" {
        let diagnostic =
            value_diagnostic.expect("only the deliberately malformed value may fail decoding");
        assert!(
            message.contains(diagnostic),
            "unrelated configuration failure: {message}"
        );
    } else {
        assert_eq!(code, "DATABASE_ERROR", "unrelated read failure: {error}");
        let lower = message.to_ascii_lowercase();
        assert!(
            ["corrupt", "malformed", "invalid page"]
                .iter()
                .any(|detail| lower.contains(detail)),
            "missing underlying storage failure: {message}"
        );
    }
}

fn assert_startup_reads_retain_sources(
    fixture: &StartupRecoveryFixture,
    check_fast_fallback: bool,
    value_diagnostic: Option<&str>,
) {
    let before = StartupRecoveryBefore::capture(fixture);
    let beads = fixture.root.join(".beads");
    let reader_inventory = complete_workspace_inventory(&beads);
    // Observational reads may safely query unaffected tables or refuse the
    // damaged storage. Neither result may reconstruct the database or audit
    // it by opening a writable connection.
    let mut reads = vec![(vec!["stats", "--json"], "observational_stats")];
    if check_fast_fallback {
        reads.push((vec!["list", "--json"], "observational_list"));
    }
    for (args, label) in reads {
        let out = startup_fixture_run(&fixture.root, &args, label);
        let payload: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|err| panic!("read must return one JSON document: {err}; {out:?}"));
        if !out.status.success() {
            assert_observational_storage_error(&payload, fixture, value_diagnostic);
        }
        assert_complete_workspace_unchanged(&beads, &reader_inventory);
        before.assert_refusal_retained_sources(fixture);
    }
}

fn assert_startup_refuses_with_diagnostics(
    fixture: &StartupRecoveryFixture,
    mutation: &[&str],
    details: &[&str],
    check_fast_fallback: bool,
) {
    assert_startup_reads_retain_sources(fixture, check_fast_fallback, None);
    let before = StartupRecoveryBefore::capture(fixture);
    for (json, label) in [(true, "refused_mutation_json"), (false, "refused_mutation")] {
        let mut args = mutation.to_vec();
        args.extend(["--no-auto-import", "--no-auto-flush"]);
        if json {
            args.push("--json");
        }
        let out = startup_fixture_run(&fixture.root, &args, label);
        assert!(
            !out.status.success(),
            "damaged-table mutation succeeded: {out:?}"
        );
        let message = if json {
            let payload: Value = serde_json::from_slice(&out.stdout)
                .unwrap_or_else(|err| panic!("stdout must be one error document: {err}; {out:?}"));
            assert!(
                matches!(
                    payload["error"]["code"].as_str(),
                    Some("SYNC_CONFLICT" | "DATABASE_ERROR")
                ),
                "{payload}"
            );
            payload["error"]["message"]
                .as_str()
                .expect("structured error message")
                .to_string()
        } else {
            assert!(
                out.stdout.is_empty(),
                "plain refusal polluted stdout: {out:?}"
            );
            String::from_utf8(out.stderr).expect("plain diagnostic")
        };
        if message.contains("Automatic database recovery refused") {
            assert_eq!(out.status.code(), Some(6));
            for detail in ["br doctor --json", ".br_recovery"]
                .into_iter()
                .chain(details.iter().copied())
            {
                assert!(
                    message.contains(detail),
                    "missing {detail:?} in diagnostic: {message}"
                );
            }
            assert!(
                message.contains(&fixture.root.join(".beads/beads.db").display().to_string()),
                "diagnostic must identify retained database: {message}"
            );
        } else {
            // A command can fail while reading the damaged relation before
            // reaching its mutation retry wrapper. Preserve that concrete
            // engine diagnostic instead of forcing a reconstruction path.
            assert!(details.is_empty(), "expected automatic refusal: {message}");
            assert_eq!(out.status.code(), Some(2));
            let lower = message.to_ascii_lowercase();
            assert!(
                ["corrupt", "malformed", "invalid page"]
                    .iter()
                    .any(|detail| lower.contains(detail)),
                "missing underlying storage failure: {message}"
            );
        }
        assert!(
            !message.contains('\u{1b}'),
            "ANSI in refusal diagnostic: {message}"
        );
        before.assert_refusal_retained_sources(fixture);
    }
}

fn readable_source_records(
    fixture: &StartupRecoveryFixture,
) -> BTreeMap<String, Vec<Vec<SqliteValue>>> {
    let scratch = isolated_tempdir();
    let source = fixture.root.join(".beads/beads.db");
    let copy = scratch.path().join("copy.db");
    fs::copy(&source, &copy).unwrap();
    for suffix in ["-wal", "-journal"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", source.display()));
        if sidecar.exists() {
            fs::copy(sidecar, scratch.path().join(format!("copy.db{suffix}"))).unwrap();
        }
    }
    let conn = Connection::open(copy.to_string_lossy().into_owned()).unwrap();
    let rows = |sql: &str| {
        conn.query(sql)
            .unwrap()
            .iter()
            .map(|row| row.values().to_vec())
            .collect::<Vec<_>>()
    };
    let mut records = BTreeMap::new();
    records.insert(
        "schema".to_owned(),
        rows("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name"),
    );
    for table in rows("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name") {
        let name = table[0].as_text().unwrap();
        if name == "blocked_issues_cache" {
            continue;
        }
        let quoted = name.replace('"', "\"\"");
        let sql = if name == "metadata" {
            "SELECT rowid, * FROM metadata WHERE key NOT IN ('needs_flush', 'blocked_cache_state') ORDER BY rowid".to_owned()
        } else if name == "sqlite_sequence" {
            "SELECT name, seq FROM sqlite_sequence ORDER BY name".to_owned()
        } else {
            format!("SELECT rowid, * FROM \"{quoted}\" ORDER BY rowid")
        };
        records.insert(name.to_owned(), rows(&sql));
    }
    conn.close().unwrap();
    records
}

fn assert_safe_write_retains_unreadable_values(fixture: &StartupRecoveryFixture, diagnostic: &str) {
    assert_startup_reads_retain_sources(fixture, false, Some(diagnostic));
    for json in [true, false] {
        let before = StartupRecoveryBefore::capture(fixture);
        let records = readable_source_records(fixture);
        let mut args = vec![
            "create",
            "Unrelated write preserves original raw values",
            "--no-auto-import",
            "--no-auto-flush",
        ];
        if json {
            args.push("--json");
        }
        let out = startup_fixture_run(&fixture.root, &args, "preserve_readable_malformed_source");
        if out.status.success() {
            let after = readable_source_records(fixture);
            assert_eq!(after["schema"], records["schema"]);
            for (table, original) in &records {
                if table == "sqlite_sequence" {
                    for reservation in original {
                        assert!(
                            after[table].iter().any(|row| row[0] == reservation[0]
                                && row[1].as_integer().unwrap()
                                    >= reservation[1].as_integer().unwrap()),
                            "lost sequence reservation: {reservation:?}"
                        );
                    }
                } else {
                    assert!(
                        original.iter().all(|row| after[table].contains(row)),
                        "unrelated write changed original {table} cells/rowids"
                    );
                }
            }
            assert_eq!(after["issues"].len(), records["issues"].len() + 1);
            assert_eq!(after["events"].len(), records["events"].len() + 1);
            assert_eq!(
                fs::read(fixture.root.join(".beads/issues.jsonl")).unwrap(),
                fixture.jsonl
            );
            assert_eq!(
                hash_workspace(&fixture.root.join(".beads/.br_recovery")),
                before.recovery_hashes
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let source = before.database_metadata.as_ref().unwrap();
                let current = fs::metadata(fixture.root.join(".beads/beads.db")).unwrap();
                assert_eq!(
                    (current.dev(), current.ino()),
                    (source.dev(), source.ino()),
                    "unrelated write replaced the original database"
                );
            }
        } else {
            let message = if json {
                let error: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(error["error"]["code"], "CONFIG_ERROR", "{error}");
                error["error"]["message"].as_str().unwrap().to_owned()
            } else {
                assert!(out.stdout.is_empty());
                String::from_utf8(out.stderr).unwrap()
            };
            assert_eq!(out.status.code(), Some(7));
            assert!(
                message.contains(diagnostic),
                "missing precise decode failure: {message}"
            );
            before.assert_refusal_retained_sources(fixture);
        }
    }
}

#[test]
fn startup_keeps_unreadable_dirty_issue_without_anomaly_reconstruction() {
    let fixture = StartupRecoveryFixture::new("dirty-row");
    fixture.damage_issue_timestamp(&fixture.db_only_id);
    assert_safe_write_retains_unreadable_values(&fixture, "damaged timestamp");
}

fn assert_preservation_failure_report(report: &Value, failed_issue_id: &str) {
    let preservation = doctor_check(report, "db.recovery_preservation");
    assert_eq!(report["ok"], false, "{report}");
    assert_eq!(preservation["status"], "error", "{report}");
    assert_eq!(report["workspace_health"], "unsafe", "{report}");
    assert_eq!(report["reliability_audit"]["health"], "unsafe", "{report}");
    assert!(
        preservation.to_string().contains(failed_issue_id),
        "diagnosis must retain the identity of the unpreserved issue: {report}"
    );
}

fn assert_failed_repair_repeats_retain_evidence(
    fixture: &StartupRecoveryFixture,
    failed_issue_id: &str,
    initial_repair: &Value,
) {
    let recovery = fixture.root.join(".beads/.br_recovery");
    let retained = hash_workspace(&recovery);
    let rebuilt = fs::read(fixture.root.join(".beads/beads.db")).unwrap();
    let diagnosed = startup_fixture_run(
        &fixture.root,
        &["doctor", "--json"],
        "diagnose_preservation_failure",
    );
    assert_eq!(diagnosed.status.code(), Some(1), "{diagnosed:?}");
    let report: Value = serde_json::from_slice(&diagnosed.stdout)
        .unwrap_or_else(|err| panic!("diagnosis must be one JSON value: {err}; {diagnosed:?}"));
    assert_preservation_failure_report(&report, failed_issue_id);
    for (flags, label, expected_exit) in [
        (&[][..], "repeat_refused", 4),
        (&["--no-db"][..], "repeat_no_db_refused", 4),
        (
            &["--no-db", "--allow-repeated-repair"][..],
            "repeat_no_db_override_refused",
            4,
        ),
        (
            &["--allow-repeated-repair"][..],
            "repeat_allowed_but_unverified",
            2,
        ),
    ] {
        let mut args = vec!["doctor", "--repair", "--json"];
        args.extend_from_slice(flags);
        let repeated = startup_fixture_run(&fixture.root, &args, label);
        assert_eq!(repeated.status.code(), Some(expected_exit), "{repeated:?}");
        let payload: Value = serde_json::from_slice(&repeated.stdout).unwrap_or_else(|err| {
            panic!("repeat stdout must be one JSON value: {err}; {repeated:?}")
        });
        assert_eq!(payload["ok"], false, "{payload}");
        assert_eq!(payload["repaired"], false, "{payload}");
        assert_eq!(payload["verified"], false, "{payload}");
        assert_eq!(payload["preservation_verified"], false, "{payload}");
        assert_eq!(payload["exit_code"], expected_exit, "{payload}");
        assert_eq!(
            payload["recovery_failure_marker"], initial_repair["recovery_failure_marker"],
            "repeated repair must identify the original unresolved evidence: {payload}"
        );
        let (action, outcome, code) = if expected_exit == 2 {
            assert_eq!(payload["database_verified"], true, "{payload}");
            assert_preservation_failure_report(&payload["report"], failed_issue_id);
            ("local_repair", "verification_failed", "fix_partial")
        } else {
            ("jsonl_rebuild", "refused", "refused_unsafe")
        };
        assert_eq!(payload["code"], code, "{payload}");
        assert_eq!(payload["recovery_audit"]["action"], action, "{payload}");
        assert_eq!(payload["recovery_audit"]["outcome"], outcome, "{payload}");
        if args.contains(&"--no-db") {
            assert_eq!(payload["database_verified"], false, "{payload}");
            assert!(
                payload["message"].as_str().is_some_and(|message| {
                    message.contains("Database-mode verification is required")
                }),
                "{payload}"
            );
        }
        assert_eq!(
            hash_workspace(&recovery),
            retained,
            "a refusal or healthy qualified no-op must leave the recovery family unchanged"
        );
        assert_eq!(
            fs::read(fixture.root.join(".beads/beads.db")).unwrap(),
            rebuilt
        );
        assert_eq!(
            fs::read(fixture.root.join(".beads/issues.jsonl")).unwrap(),
            fixture.jsonl
        );
    }
    assert_damaged_repeat_rebuild_retains_evidence(fixture, failed_issue_id);
}

fn assert_damaged_repeat_rebuild_retains_evidence(
    fixture: &StartupRecoveryFixture,
    failed_issue_id: &str,
) {
    // Keep the healthy no-op fixture intact while proving that an explicitly
    // allowed repair can reconstruct a newly damaged copy without clearing
    // the unresolved preservation loss from the first repair.
    let root = fixture.root.join("damaged-replay");
    copy_startup_fixture_tree(&fixture.root.join(".beads"), &root.join(".beads"));
    let damaged = StartupRecoveryFixture {
        root,
        issue_id: fixture.issue_id.clone(),
        dependency_id: fixture.dependency_id.clone(),
        tombstone_id: fixture.tombstone_id.clone(),
        db_only_id: fixture.db_only_id.clone(),
        jsonl: fixture.jsonl.clone(),
    };
    damaged.add_recoverable_anomaly();
    let before = StartupRecoveryBefore::capture(&damaged);
    let out = startup_fixture_run(
        &damaged.root,
        &["doctor", "--repair", "--allow-repeated-repair", "--json"],
        "damaged_repeat_rebuild",
    );
    assert_partial_preservation_repair(&damaged.root, &out, &[failed_issue_id]);
    before.assert_repair_retained_sources(&damaged);
}

fn seed_retained_orphan_shm(root: &Path, sentinel: &[u8]) {
    checkpoint_fixture_database(&root.join(".beads/beads.db"));
    let retained = root.join("retained-pre-orphan-sidecars");
    fs::create_dir_all(&retained).expect("retain original sidecars");
    for name in ["beads.db-wal", "beads.db-shm"] {
        let path = root.join(".beads").join(name);
        if path.exists() {
            fs::rename(path, retained.join(name)).expect("retain checkpointed sidecar");
        }
    }
    fs::write(root.join(".beads/beads.db-shm"), sentinel).expect("seed orphan SHM");
}

#[test]
fn repair_keeps_preservation_unverified_after_later_local_sidecar_repair() {
    let fixture = StartupRecoveryFixture::new("doctor-553-later-local");
    fixture.damage_issue_timestamp(&fixture.db_only_id);
    let first = startup_fixture_run(
        &fixture.root,
        &["doctor", "--repair", "--json"],
        "first_loss_bearing_repair",
    );
    let first = assert_partial_preservation_repair(&fixture.root, &first, &[&fixture.db_only_id]);
    let root = fixture.root.join("local-replay");
    copy_startup_fixture_tree(&fixture.root.join(".beads"), &root.join(".beads"));
    let marker = root.join(".beads").join(
        Path::new(first["recovery_failure_marker"].as_str().unwrap())
            .strip_prefix(fixture.root.join(".beads"))
            .expect("first marker belongs to the original fixture"),
    );
    let sentinel = b"doctor-553 retained orphan SHM";
    seed_retained_orphan_shm(&root, sentinel);
    let recovery = root.join(".beads/.br_recovery");
    let retained = hash_workspace(&recovery);

    let before = startup_fixture_run(&root, &["doctor", "--json"], "before_local_repair");
    assert_eq!(before.status.code(), Some(1), "{before:?}");
    let before: Value = serde_json::from_slice(&before.stdout).expect("one diagnosis JSON value");
    assert_eq!(doctor_check(&before, "db.sidecars")["status"], "error");
    assert_preservation_failure_report(&before, &fixture.db_only_id);

    let out = startup_fixture_run(
        &root,
        &["doctor", "--repair", "--allow-repeated-repair", "--json"],
        "local_repair_after_preservation_loss",
    );
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let repair: Value =
        serde_json::from_slice(&out.stdout).expect("one partial local-repair result");
    assert_eq!(repair["ok"], false, "{repair}");
    assert_eq!(repair["repaired"], true, "{repair}");
    assert_eq!(repair["database_verified"], true, "{repair}");
    assert_eq!(repair["preservation_verified"], false, "{repair}");
    assert_eq!(repair["verified"], false, "{repair}");
    assert_eq!(repair["code"], "fix_partial", "{repair}");
    assert_eq!(repair["exit_code"], 2, "{repair}");
    assert_eq!(repair["recovery_audit"]["action"], "local_repair");
    assert_eq!(repair["recovery_audit"]["outcome"], "verification_failed");
    assert!(
        repair["recovery_audit"]["applied_actions"]
            .as_array()
            .is_some_and(|actions| actions
                .iter()
                .any(|action| action == "quarantined_artifacts")),
        "the separate sidecar error must actually be repaired: {repair}"
    );
    assert_eq!(
        repair["recovery_failure_marker"],
        marker.display().to_string()
    );
    assert_preservation_failure_report(&repair["report"], &fixture.db_only_id);
    assert_preservation_failure_report(&repair["post_repair"], &fixture.db_only_id);
    assert_eq!(
        doctor_check(&repair["post_repair"], "db.sidecars")["status"],
        "ok"
    );
    assert_eq!(
        hash_workspace(&recovery),
        retained,
        "local repair must retain the original evidence without another JSONL rebuild family"
    );
    assert_eq!(
        fs::read(single_run_dir(&root).join("quarantine/.beads/beads.db-shm")).unwrap(),
        sentinel,
        "the local repair must retain the exact orphan sidecar"
    );
    assert_eq!(
        fs::read(root.join(".beads/issues.jsonl")).unwrap(),
        fixture.jsonl
    );
    let storage = beads_rust::storage::SqliteStorage::open(&root.join(".beads/beads.db")).unwrap();
    assert!(storage.get_issue(&fixture.db_only_id).unwrap().is_none());
    assert_eq!(
        storage.get_issue(&fixture.issue_id).unwrap().unwrap().title,
        "unflushed local title"
    );
}

#[test]
fn repair_rebuild_reports_dirty_restore_failure_and_retains_repeat_evidence() {
    let fixture = StartupRecoveryFixture::new("doctor-553-dirty-restore");
    fixture.add_recoverable_anomaly();
    let db_path = fixture.root.join(".beads/beads.db");
    let conn = Connection::open(db_path.to_string_lossy().into_owned())
        .expect("open fixture for relationship damage");
    // This remains readable TEXT during snapshotting. The restored dependency
    // must pass import's JSON validation, which deterministically rejects it
    // after the replacement database has been installed.
    conn.execute_with_params(
        "UPDATE dependencies SET metadata = 'not JSON' WHERE issue_id = ?1",
        &[fsqlite_types::SqliteValue::from(fixture.issue_id.as_str())],
    )
    .expect("seed readable but unrestorable dependency metadata");
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        .expect("checkpoint relationship damage");
    conn.close().expect("close damaged relationship fixture");
    let source = beads_rust::storage::SqliteStorage::open(&db_path)
        .expect("source database remains readable");
    assert_eq!(
        source.get_dependencies_full(&fixture.issue_id).unwrap()[0]
            .metadata
            .as_deref(),
        Some("not JSON")
    );
    assert_eq!(
        source.get_issue(&fixture.issue_id).unwrap().unwrap().title,
        "unflushed local title"
    );
    assert!(source.get_issue(&fixture.db_only_id).unwrap().is_some());
    drop(source);
    let before = StartupRecoveryBefore::capture(&fixture);

    let out = startup_fixture_run(
        &fixture.root,
        &["doctor", "--repair", "--json"],
        "partial_dirty_restore",
    );
    let repair = assert_partial_preservation_repair(
        &fixture.root,
        &out,
        &[&fixture.issue_id, "restore", "metadata"],
    );
    assert_eq!(repair["preserved_dirty_issues"], 0, "{repair}");
    assert_eq!(
        repair["preserved_dirty_issue_ids"],
        serde_json::json!([]),
        "{repair}"
    );
    assert_eq!(repair["preserved_tombstones"], 1, "{repair}");
    before.assert_repair_retained_sources(&fixture);

    let rebuilt =
        beads_rust::storage::SqliteStorage::open(&db_path).expect("open reconstructed database");
    assert_eq!(
        rebuilt.get_issue(&fixture.issue_id).unwrap().unwrap().title,
        "flushed title",
        "failed dirty restore must roll back the whole dirty batch"
    );
    assert!(rebuilt.get_issue(&fixture.db_only_id).unwrap().is_none());
    assert!(
        rebuilt
            .get_dependencies_full(&fixture.issue_id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        rebuilt
            .get_issue(&fixture.tombstone_id)
            .unwrap()
            .unwrap()
            .status,
        beads_rust::model::Status::Tombstone,
        "independently successful tombstone restoration must survive"
    );
    drop(rebuilt);
    assert_failed_repair_repeats_retain_evidence(&fixture, &fixture.issue_id, &repair);
}

#[test]
fn repair_rebuild_reports_unreadable_dirty_issue_and_repeated_loss() {
    let fixture = StartupRecoveryFixture::new("doctor-553-dirty-row");
    fixture.damage_issue_timestamp(&fixture.db_only_id);
    let before = StartupRecoveryBefore::capture(&fixture);
    let plain_root = fixture.root.join("plain-replay");
    copy_startup_fixture_tree(&fixture.root.join(".beads"), &plain_root.join(".beads"));

    let out = startup_fixture_run(
        &fixture.root,
        &["doctor", "--repair", "--json"],
        "partial_dirty_repair",
    );
    let repair =
        assert_partial_preservation_repair(&fixture.root, &out, &[&fixture.db_only_id, "dirty"]);
    before.assert_repair_retained_sources(&fixture);
    assert!(
        repair["preserved_dirty_issue_ids"]
            .as_array()
            .expect("preserved issue IDs")
            .iter()
            .all(|id| id != fixture.db_only_id.as_str()),
        "an unreadable issue must not be counted as preserved: {repair}"
    );
    let storage = beads_rust::storage::SqliteStorage::open(&fixture.root.join(".beads/beads.db"))
        .expect("open reconstructed database");
    assert!(storage.get_issue(&fixture.db_only_id).unwrap().is_none());
    assert_eq!(
        storage.get_issue(&fixture.issue_id).unwrap().unwrap().title,
        "unflushed local title",
        "readable local changes still recover"
    );
    drop(storage);

    let plain = startup_fixture_run(
        &plain_root,
        &["doctor", "--repair"],
        "partial_dirty_repair_text",
    );
    assert_eq!(plain.status.code(), Some(2), "{plain:?}");
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&plain.stdout),
        String::from_utf8_lossy(&plain.stderr)
    );
    for detail in [
        "NOT fully preserved",
        fixture.db_only_id.as_str(),
        "verification",
        ".verification-failed.json",
        "HEALTH workspace: unsafe",
    ] {
        assert!(
            diagnostic.contains(detail),
            "missing {detail:?}: {diagnostic}"
        );
    }
    assert!(
        !diagnostic.contains("Repair complete:"),
        "partial recovery must not announce unqualified completion: {diagnostic}"
    );
    assert!(!diagnostic.contains('\u{1b}'), "{diagnostic}");
    assert_failed_repair_repeats_retain_evidence(&fixture, &fixture.db_only_id, &repair);
}

#[test]
fn startup_keeps_unrepresentable_dirty_notes_without_anomaly_reconstruction() {
    let fixture = StartupRecoveryFixture::new("dirty-notes");
    fixture.add_recoverable_anomaly();
    let db_path = fixture.root.join(".beads/beads.db");
    let conn = Connection::open(db_path.to_string_lossy().into_owned())
        .expect("open fixture for unrepresentable notes");
    assert_eq!(
        conn.execute_with_params(
            "UPDATE issues SET notes = X'ff' WHERE id = ?1",
            &[fsqlite_types::SqliteValue::from(fixture.issue_id.as_str())],
        )
        .expect("seed BLOB-valued notes on the dirty issue"),
        1
    );
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        .expect("checkpoint unrepresentable notes");
    conn.close().expect("close unrepresentable-notes fixture");
    assert_safe_write_retains_unreadable_values(&fixture, "notes");
}

#[test]
fn startup_keeps_unreadable_tombstone_without_anomaly_reconstruction() {
    let fixture = StartupRecoveryFixture::new("tombstone");
    fixture.damage_issue_timestamp(&fixture.tombstone_id);
    assert_safe_write_retains_unreadable_values(&fixture, "damaged timestamp");
}

#[test]
fn startup_auto_recovery_refuses_unreadable_dirty_markers() {
    let fixture = StartupRecoveryFixture::new("dirty-markers");
    fixture.damage_table_page("dirty_issues");
    assert_startup_refuses_with_diagnostics(
        &fixture,
        &["create", "Refused dirty-marker write"],
        &[],
        false,
    );
}

#[test]
fn repair_reports_partial_for_unreadable_dirty_state_and_refuses_replay() {
    for damage in ["dirty-row", "dirty-markers"] {
        let fixture = StartupRecoveryFixture::new(damage);
        if damage == "dirty-row" {
            fixture.damage_issue_timestamp(&fixture.db_only_id);
        } else {
            fixture.damage_table_page("dirty_issues");
        }
        let source = fs::read(fixture.root.join(".beads/beads.db")).unwrap();
        let out = startup_fixture_run(
            &fixture.root,
            &["doctor", "--repair", "--json"],
            "partial_repair",
        );
        let repair = assert_partial_rebuild(&fixture.root, &out);
        assert_eq!(
            repair["database_verified"], true,
            "reconstruction health is separate from preservation: {repair}"
        );
        assert!(
            repair["dirty_preservation_warnings"]
                .as_array()
                .is_some_and(|warnings| {
                    warnings
                        .iter()
                        .any(|warning| warning.as_str().is_some_and(|text| text.contains("dirty")))
                }),
            "{repair}"
        );
        assert_eq!(
            fs::read(fixture.root.join(".beads/issues.jsonl")).unwrap(),
            fixture.jsonl
        );
        let recovery = fixture.root.join(".beads/.br_recovery");
        let hashes = hash_workspace(&recovery);
        assert!(
            hashes.values().any(|hash| hash == &sha256_hex(&source)),
            "original family retained"
        );
        let rebuilt = fs::read(fixture.root.join(".beads/beads.db")).unwrap();
        let retry = startup_fixture_run(
            &fixture.root,
            &["doctor", "--repair", "--json"],
            "refused_replay",
        );
        assert_eq!(retry.status.code(), Some(4), "{retry:?}");
        let refused: Value = serde_json::from_slice(&retry.stdout).expect("one refusal JSON value");
        assert_eq!(refused["repaired"], false, "{refused}");
        assert_eq!(refused["verified"], false, "{refused}");
        assert_eq!(refused["recovery_audit"]["outcome"], "refused", "{refused}");
        assert_eq!(
            refused["recovery_failure_marker"],
            repair["recovery_failure_marker"]
        );
        assert_eq!(
            hash_workspace(&recovery),
            hashes,
            "retry must retain all evidence"
        );
        assert_eq!(
            fs::read(fixture.root.join(".beads/beads.db")).unwrap(),
            rebuilt
        );
        let allowed = startup_fixture_run(
            &fixture.root,
            &["doctor", "--repair", "--allow-repeated-repair", "--json"],
            "qualified_replay",
        );
        assert_eq!(allowed.status.code(), Some(2), "{allowed:?}");
        let qualified: Value =
            serde_json::from_slice(&allowed.stdout).expect("one qualified result");
        assert_eq!(qualified["verified"], false, "{qualified}");
        assert_eq!(qualified["preservation_verified"], false, "{qualified}");
        assert_eq!(
            qualified["recovery_audit"]["outcome"], "verification_failed",
            "{qualified}"
        );
        assert_eq!(
            hash_workspace(&recovery),
            hashes,
            "override must retain prior evidence"
        );
    }
}

#[test]
fn repair_human_output_names_incomplete_preservation_and_fails() {
    let fixture = StartupRecoveryFixture::new("human-partial");
    fixture.damage_issue_timestamp(&fixture.db_only_id);
    let out = startup_fixture_run(&fixture.root, &["doctor", "--repair"], "human_partial");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("Database reconstruction complete"), "{text}");
    assert!(
        text.contains("Unflushed change NOT fully preserved"),
        "{text}"
    );
    assert!(text.contains(&fixture.db_only_id), "{text}");
    assert!(text.contains("preservation_verified=false"), "{text}");
}

#[test]
fn repair_missing_database_without_orphan_data_verifies() {
    let tmp = isolated_tempdir();
    let root = tmp.path();
    br_init(root);
    let created = startup_fixture_succeeds(root, &["create", "exported issue", "--json"], "create");
    startup_fixture_succeeds(root, &["sync", "--flush-only", "--json"], "flush");
    let beads = root.join(".beads");
    checkpoint_fixture_database(&beads.join("beads.db"));
    let jsonl = fs::read(beads.join("issues.jsonl")).unwrap();
    let retained = root.join("retained-missing-family");
    fs::create_dir_all(&retained).unwrap();
    for entry in fs::read_dir(&beads).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().to_string_lossy().starts_with("beads.db") {
            fs::rename(entry.path(), retained.join(entry.file_name())).unwrap();
        }
    }
    let repair =
        startup_fixture_succeeds(root, &["doctor", "--repair", "--json"], "missing_repair");
    assert_eq!(repair["repaired"], true, "{repair}");
    assert_eq!(repair["verified"], true, "{repair}");
    assert_eq!(repair["database_verified"], true, "{repair}");
    assert_eq!(repair["preservation_verified"], true, "{repair}");
    assert_eq!(repair["recovery_audit"]["outcome"], "verified", "{repair}");
    assert!(repair["recovery_failure_marker"].is_null(), "{repair}");
    assert_eq!(fs::read(beads.join("issues.jsonl")).unwrap(), jsonl);
    startup_fixture_succeeds(
        root,
        &["show", created["id"].as_str().unwrap(), "--json"],
        "show_restored",
    );
    assert!(retained.join("beads.db").is_file());
}

#[test]
fn repair_does_not_verify_unreadable_database_only_history() {
    let fixture = StartupRecoveryFixture::new("history-partial");
    fixture.damage_table_page("events");
    let out = startup_fixture_run(
        &fixture.root,
        &["doctor", "--repair", "--json"],
        "history_partial",
    );
    let repair = assert_partial_rebuild(&fixture.root, &out);
    assert!(
        repair["history_preservation_warnings"]
            .as_array()
            .is_some_and(|warnings| {
                warnings
                    .iter()
                    .any(|warning| warning.as_str().is_some_and(|text| text.contains("events")))
            }),
        "{repair}"
    );
}

#[test]
fn startup_auto_recovery_refuses_unreadable_relationships() {
    for table in ["comments", "labels", "dependencies"] {
        let fixture = StartupRecoveryFixture::new(table);
        fixture.damage_table_page(table);
        let mutation = match table {
            "comments" => vec!["comments", "add", &fixture.issue_id, "Must not be added"],
            "labels" => vec!["label", "add", &fixture.issue_id, "must-not-be-added"],
            "dependencies" => vec!["dep", "add", &fixture.db_only_id, &fixture.dependency_id],
            _ => unreachable!(),
        };
        assert_startup_refuses_with_diagnostics(&fixture, &mutation, &[], false);
        let before = StartupRecoveryBefore::capture(&fixture);
        let out = startup_fixture_run(
            &fixture.root,
            &["doctor", "--repair", "--json"],
            "explicit_relationship_repair",
        );
        assert_partial_preservation_repair(&fixture.root, &out, &[&fixture.issue_id, table]);
        before.assert_repair_retained_sources(&fixture);
        let shown = startup_fixture_succeeds(
            &fixture.root,
            &["show", &fixture.issue_id, "--json"],
            "show_after_explicit_repair",
        );
        assert_eq!(shown[0]["title"], "unflushed local title");
        let storage =
            beads_rust::storage::SqliteStorage::open(&fixture.root.join(".beads/beads.db"))
                .expect("open partially preserved database");
        let comments = storage.get_comments(&fixture.issue_id).unwrap();
        assert!(
            comments
                .iter()
                .any(|comment| comment.body == "flushed comment")
        );
        assert_eq!(
            comments
                .iter()
                .any(|comment| comment.body == "unflushed comment"),
            table != "comments",
            "readable unflushed comments survive; unreadable comments use the JSONL copy"
        );
        assert_eq!(
            storage
                .get_labels(&fixture.issue_id)
                .unwrap()
                .iter()
                .any(|label| label == "unflushed-label"),
            table != "labels"
        );
        assert_eq!(
            storage
                .get_dependencies_full(&fixture.issue_id)
                .unwrap()
                .iter()
                .any(|dependency| dependency.depends_on_id == fixture.dependency_id),
            table != "dependencies"
        );
        assert!(storage.get_issue(&fixture.db_only_id).unwrap().is_some());
        drop(storage);
        if table != "dependencies" {
            let ready = startup_fixture_succeeds(
                &fixture.root,
                &["ready", "--json"],
                "ready_after_explicit_repair",
            );
            let ready = ready.as_array().expect("ready issue list");
            assert!(ready.iter().all(|issue| issue["id"] != fixture.issue_id));
            assert!(ready.iter().any(|issue| issue["id"] == fixture.db_only_id));
        }
    }
}

#[test]
fn startup_auto_recovery_refuses_open_error() {
    let fixture = StartupRecoveryFixture::new("open-error");
    let db_path = fixture.root.join(".beads/beads.db");
    // Keep every page containing the unflushed records, but damage the
    // SQLite signature so the original storage cannot even be opened.
    damage_startup_fixture_bytes(&db_path, 0, &[0xff; 16]);
    let source = fs::read(&db_path).expect("header-damaged source");
    assert!(
        source
            .windows(fixture.db_only_id.len())
            .any(|bytes| bytes == fixture.db_only_id.as_bytes())
    );
    assert_startup_refuses_with_diagnostics(
        &fixture,
        &["create", "Refused open-error mutation"],
        &["open", "unflushed"],
        true,
    );

    let out = startup_fixture_run(
        &fixture.root,
        &["doctor", "--repair", "--json"],
        "explicit_open_error_repair",
    );
    assert_partial_preservation_repair(&fixture.root, &out, &["could not be opened", "unflushed"]);
    startup_fixture_succeeds(
        &fixture.root,
        &["list", "--json"],
        "list_after_explicit_repair",
    );
    let original_hash = sha256_hex(&source);
    assert!(
        hash_workspace(&fixture.root.join(".beads/.br_recovery"))
            .values()
            .any(|hash| hash == &original_hash),
        "explicit repair must retain the database whose unreadable header hid unflushed state"
    );
}

#[test]
fn startup_auto_recovery_refuses_orphan_wal_before_explicit_repair() {
    let fixture = StartupRecoveryFixture::new("orphan-wal");
    let beads = fixture.root.join(".beads");
    let db_path = beads.join("beads.db");
    let wal_path = beads.join("beads.db-wal");
    let sentinel = "WAL-only unflushed edit requiring explicit repair";
    let mut conn = Connection::open(db_path.to_string_lossy().into_owned())
        .expect("open fixture to create committed WAL");
    conn.execute("PRAGMA journal_mode=WAL").unwrap();
    conn.execute("PRAGMA wal_autocheckpoint=0").unwrap();
    conn.execute_with_params(
        "UPDATE issues SET title = ?1 WHERE id = ?2",
        &[
            fsqlite_types::SqliteValue::from(sentinel),
            fsqlite_types::SqliteValue::from(fixture.db_only_id.as_str()),
        ],
    )
    .expect("write real WAL-only issue edit");
    conn.close_without_checkpoint_in_place()
        .expect("leave committed WAL available");
    drop(conn);
    let main_bytes = fs::read(&db_path).expect("original main database");
    let wal_bytes = fs::read(&wal_path).expect("committed fixture WAL");
    assert!(
        !main_bytes
            .windows(sentinel.len())
            .any(|bytes| bytes == sentinel.as_bytes())
    );
    assert!(
        wal_bytes
            .windows(sentinel.len())
            .any(|bytes| bytes == sentinel.as_bytes()),
        "the orphan sidecar must contain a real uncheckpointed issue edit"
    );
    let retained_main = fixture.root.join("retained-missing-main/beads.db");
    fs::create_dir_all(retained_main.parent().unwrap()).unwrap();
    fs::rename(&db_path, &retained_main).expect("retain the now-missing main database");

    assert_startup_refuses_with_diagnostics(
        &fixture,
        &["create", "Refused orphan-WAL mutation"],
        &["orphaned sidecar", "beads.db-wal"],
        true,
    );
    assert!(
        !db_path.exists(),
        "automatic refusal must leave the main file absent"
    );
    let out = startup_fixture_run(
        &fixture.root,
        &["doctor", "--repair", "--json"],
        "explicit_orphan_wal_repair",
    );
    assert_partial_preservation_repair(
        &fixture.root,
        &out,
        &["orphaned sidecar", "beads.db-wal", "unflushed"],
    );
    assert_eq!(fs::read(&retained_main).unwrap(), main_bytes);
    let wal_hash = sha256_hex(&wal_bytes);
    let run_dir = single_run_dir(&fixture.root);
    assert!(
        hash_workspace(&run_dir.join("quarantine"))
            .values()
            .any(|hash| hash == &wal_hash),
        "explicit repair must retain the exact unflushed WAL in its run quarantine"
    );
    startup_fixture_succeeds(
        &fixture.root,
        &["list", "--json"],
        "list_after_orphan_repair",
    );
}

fn assert_complete_recovered_unflushed_state(
    fixture: &StartupRecoveryFixture,
    before: &StartupRecoveryBefore,
) {
    let listed =
        startup_fixture_succeeds(&fixture.root, &["list", "--json"], "list_after_recovery");
    assert!(
        listed["issues"]
            .as_array()
            .expect("unchanged list envelope")
            .iter()
            .any(|issue| issue["id"] == fixture.db_only_id)
    );
    let storage = beads_rust::storage::SqliteStorage::open(&fixture.root.join(".beads/beads.db"))
        .expect("open recovered database");
    assert_eq!(
        storage.get_issue(&fixture.issue_id).unwrap().unwrap().title,
        "unflushed local title"
    );
    assert_eq!(
        storage.get_labels(&fixture.issue_id).unwrap(),
        vec!["unflushed-label"]
    );
    assert!(
        storage
            .get_dependencies_full(&fixture.issue_id)
            .unwrap()
            .iter()
            .any(|dependency| dependency.depends_on_id == fixture.dependency_id)
    );
    let comments = storage.get_comments(&fixture.issue_id).unwrap();
    assert!(
        comments
            .iter()
            .any(|comment| comment.body == "flushed comment")
    );
    assert!(
        comments
            .iter()
            .any(|comment| comment.body == "unflushed comment")
    );
    assert_eq!(
        storage
            .get_issue(&fixture.tombstone_id)
            .unwrap()
            .unwrap()
            .status,
        beads_rust::model::Status::Tombstone
    );
    let dirty = storage.get_dirty_issue_ids().unwrap();
    for id in [
        &fixture.issue_id,
        &fixture.tombstone_id,
        &fixture.db_only_id,
    ] {
        assert!(
            dirty.contains(id),
            "preserved issue must remain dirty: {id}; {dirty:?}"
        );
    }
    assert_eq!(
        fs::read(fixture.root.join(".beads/issues.jsonl")).unwrap(),
        fixture.jsonl
    );
    let original_hash = sha256_hex(&before.family[&fixture.root.join(".beads/beads.db")]);
    assert!(
        hash_workspace(&fixture.root.join(".beads/.br_recovery"))
            .values()
            .any(|hash| hash == &original_hash),
        "successful recovery must retain its original database"
    );
}

#[test]
fn read_keeps_complete_unflushed_state_until_explicit_repair() {
    let fixture = StartupRecoveryFixture::new("complete");
    fixture.add_recoverable_anomaly();
    let before = StartupRecoveryBefore::capture(&fixture);
    startup_fixture_succeeds(&fixture.root, &["stats", "--json"], "observational_stats");
    before.assert_refusal_retained_sources(&fixture);
    let repair = startup_fixture_succeeds(
        &fixture.root,
        &["doctor", "--repair", "--json"],
        "explicit_recovery_after_read",
    );
    assert_eq!(repair["preservation_verified"], true, "{repair}");
    assert_complete_recovered_unflushed_state(&fixture, &before);
}

#[test]
fn repair_rebuild_verifies_complete_unflushed_state() {
    let fixture = StartupRecoveryFixture::new("doctor-553-complete");
    fixture.add_recoverable_anomaly();
    let before = StartupRecoveryBefore::capture(&fixture);
    let repair = startup_fixture_succeeds(
        &fixture.root,
        &["doctor", "--repair", "--json"],
        "lossless_repair",
    );
    assert_eq!(repair["repaired"], true, "{repair}");
    assert_eq!(repair["database_verified"], true, "{repair}");
    assert_eq!(repair["preservation_verified"], true, "{repair}");
    assert_eq!(repair["verified"], true, "{repair}");
    assert_eq!(repair["recovery_audit"]["outcome"], "verified", "{repair}");
    for field in [
        "dirty_preservation_warnings",
        "history_preservation_warnings",
    ] {
        assert_eq!(repair[field], serde_json::json!([]), "{repair}");
    }
    assert!(repair["recovery_failure_marker"].is_null(), "{repair}");
    assert_complete_recovered_unflushed_state(&fixture, &before);
    before.assert_repair_retained_sources(&fixture);
}

#[test]
fn repair_rebuild_verifies_missing_database_without_data_sidecars() {
    let temp = isolated_tempdir();
    let root = temp.path();
    br_init(root);
    let created = startup_fixture_succeeds(
        root,
        &["create", "fully exported issue", "--json"],
        "create_exported_issue",
    );
    startup_fixture_succeeds(root, &["sync", "--flush-only", "--json"], "flush");
    let beads = root.join(".beads");
    let jsonl = fs::read(beads.join("issues.jsonl")).unwrap();
    checkpoint_fixture_database(&beads.join("beads.db"));
    let retained = root.join("retained-database-family");
    fs::create_dir_all(&retained).expect("retain missing-database fixture source");
    for entry in fs::read_dir(&beads).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().to_string_lossy().starts_with("beads.db") {
            fs::rename(entry.path(), retained.join(entry.file_name()))
                .expect("retain complete fixture family outside the workspace");
        }
    }
    assert!(!beads.join("beads.db").exists());
    let retained_hashes = hash_workspace(&retained);
    let repair = startup_fixture_succeeds(
        root,
        &["doctor", "--repair", "--json"],
        "missing_database_repair",
    );
    assert_eq!(repair["repaired"], true, "{repair}");
    assert_eq!(repair["database_verified"], true, "{repair}");
    assert_eq!(repair["preservation_verified"], true, "{repair}");
    assert_eq!(repair["verified"], true, "{repair}");
    assert_eq!(repair["preserved_dirty_issues"], 0, "{repair}");
    assert_eq!(repair["recovery_audit"]["outcome"], "verified", "{repair}");
    for field in [
        "dirty_preservation_warnings",
        "history_preservation_warnings",
    ] {
        assert_eq!(repair[field], serde_json::json!([]), "{repair}");
    }
    assert!(repair["recovery_failure_marker"].is_null(), "{repair}");
    assert_eq!(hash_workspace(&retained), retained_hashes);
    assert_eq!(fs::read(beads.join("issues.jsonl")).unwrap(), jsonl);
    let listed = startup_fixture_succeeds(root, &["list", "--json"], "list_rebuilt_database");
    assert_eq!(listed["issues"][0]["id"], created["id"], "{listed}");
}

#[test]
fn repair_rebuild_reports_unreadable_history_without_dirty_state_loss() {
    let fixture = StartupRecoveryFixture::new("doctor-553-history");
    fixture.damage_table_page("events");
    let before = StartupRecoveryBefore::capture(&fixture);
    let out = startup_fixture_run(
        &fixture.root,
        &["doctor", "--repair", "--json"],
        "partial_history_repair",
    );
    let repair = assert_partial_preservation_repair(&fixture.root, &out, &["events"]);
    assert_eq!(
        repair["dirty_preservation_warnings"],
        serde_json::json!([]),
        "{repair}"
    );
    assert_complete_recovered_unflushed_state(&fixture, &before);
    before.assert_repair_retained_sources(&fixture);
}

/// One damaged `comments` page must not cost every unflushed issue its local
/// edits. Before the fix the pre-rebuild snapshot could not read any dirty
/// issue row (the keyed lookup fails on the foreign damaged page), so
/// `--repair` rebuilt from the JSONL, dropped the unflushed title edit, and
/// still reported a verified success with nothing preserved.
#[test]
fn repair_rebuild_keeps_dirty_rows_and_names_unreadable_comments() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    br_init(&root);
    let create = br_cmd(&root)
        .args(["create", "--title", "flushed title", "--json"])
        .output()
        .expect("br create spawned");
    assert!(create.status.success(), "br create failed");
    let id = parse_trailing_json(&String::from_utf8_lossy(&create.stdout))["id"]
        .as_str()
        .expect("created id")
        .to_string();
    let flush = br_cmd(&root)
        .args(["sync", "--flush-only"])
        .output()
        .expect("br sync spawned");
    assert!(flush.status.success(), "br sync --flush-only failed");
    for args in [
        vec![
            "update",
            &id,
            "--title",
            "unflushed local title",
            "--no-auto-flush",
        ],
        vec![
            "comments",
            "add",
            &id,
            "unflushed comment",
            "--no-auto-flush",
        ],
    ] {
        let out = br_cmd(&root).args(&args).output().expect("br spawned");
        assert!(out.status.success(), "br {args:?} failed");
    }

    let db_path = root.join(".beads").join("beads.db");
    let conn = Connection::open(db_path.to_string_lossy().into_owned()).expect("open database");
    let comments_root = conn
        .query_row("SELECT rootpage FROM sqlite_master WHERE name = 'comments'")
        .expect("read comments root")
        .get(0)
        .and_then(fsqlite_types::SqliteValue::as_integer)
        .expect("integer root page");
    let page_size = conn
        .query_row("PRAGMA page_size")
        .expect("read page size")
        .get(0)
        .and_then(fsqlite_types::SqliteValue::as_integer)
        .expect("integer page size");
    conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        .expect("checkpoint comments fixture without removing sidecars");
    conn.close().expect("checkpointing close");
    {
        use std::os::unix::fs::FileExt;
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&db_path)
            .expect("open db rw");
        let offset = u64::try_from((comments_root - 1) * page_size).expect("page offset");
        file.write_at(&[0xff; 8], offset)
            .expect("damage comments root");
    }

    let out = br_cmd(&root)
        .args(["doctor", "--repair", "--json"])
        .output()
        .expect("br doctor --repair spawned");
    let repair = assert_partial_preservation_repair(&root, &out, &[&id, "comments"]);
    assert!(
        repair["preserved_dirty_issue_ids"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|preserved| preserved == id.as_str())),
        "the dirty issue row must be preserved: {repair}"
    );
    let warnings = repair["dirty_preservation_warnings"]
        .as_array()
        .expect("unpreservable comments must be reported, not dropped silently");
    assert!(
        warnings.iter().any(|warning| warning
            .as_str()
            .is_some_and(|text| text.contains(id.as_str()) && text.contains("comments"))),
        "warnings must name the issue and the unreadable comments: {repair}"
    );

    let show = br_cmd(&root)
        .args(["show", &id, "--json"])
        .output()
        .expect("br show spawned");
    assert!(
        show.status.success(),
        "preserved issue {id} must be readable"
    );
    let shown: Value = serde_json::from_slice(&show.stdout).expect("show --json array");
    assert_eq!(shown[0]["title"], "unflushed local title", "show: {shown}");
}

#[test]
fn e2e_reviewed_schema_migration_refuses_current_layout_with_historical_stamp() {
    let temp = isolated_tempdir();
    let root = temp.path();
    br_init(root);
    let db_path = root.join(".beads/beads.db");
    let conn = Connection::open(db_path.to_string_lossy().into_owned()).expect("open current db");
    conn.execute("DROP TABLE gate_result_history")
        .expect("remove gate history");
    conn.execute("PRAGMA user_version = 14")
        .expect("stamp mismatched historical version");
    conn.close().expect("close mismatched fixture");
    let before = fs::read(&db_path).expect("read mismatched source");

    let plan = br_cmd(root)
        .args(["doctor", "migrate-schema", "plan", "--json"])
        .output()
        .expect("migration plan spawned");
    assert!(
        !plan.status.success(),
        "a version stamp cannot establish eligibility"
    );
    let payload = parse_trailing_json(&String::from_utf8_lossy(&plan.stdout));
    assert_eq!(payload["error"]["code"], "CONFIG_ERROR");
    assert!(payload["error"]["message"].as_str().is_some_and(|message| {
        message.contains("unsupported historical shape for core table issues")
    }));
    assert_eq!(fs::read(&db_path).expect("read refused source"), before);
    assert_eq!(db_user_version(&db_path), 14);
}

#[test]
#[allow(clippy::too_many_lines)]
fn e2e_reviewed_schema_migration_plan_apply_barrier_and_non_deleting_undo() {
    let temp = isolated_tempdir();
    let root = temp.path().to_path_buf();
    let beads_dir = root.join(".beads");
    fs::create_dir_all(&beads_dir).expect("create historical workspace");
    let db_path = root.join(".beads/beads.db");
    // Derive v14 from the frozen d1b90640 schema-15 fixture by removing the
    // v15 gate-history table below. A current init plus a version stamp would
    // retain later columns and the typed key, and must remain ineligible.
    let fixture = include_bytes!("fixtures/schema_migration/schema15_pre384_era.db.gz");
    let mut source = Vec::new();
    GzDecoder::new(fixture.as_slice())
        .read_to_end(&mut source)
        .expect("decode historical schema-15 fixture");
    fs::write(&db_path, source).expect("install historical database");
    fs::write(
        beads_dir.join("issues.jsonl"),
        include_bytes!("fixtures/schema_migration/schema15_issues.jsonl"),
    )
    .expect("install historical JSONL");
    fs::write(
        beads_dir.join("config.yaml"),
        include_bytes!("fixtures/schema_migration/schema15_config.yaml"),
    )
    .expect("install historical config");
    assert_eq!(db_user_version(&db_path), 15);

    {
        let conn =
            Connection::open(db_path.to_string_lossy().into_owned()).expect("open initialized db");
        conn.execute(
            "INSERT INTO issues (
                id, title, status, priority, issue_type, created_at, updated_at
             ) VALUES (
                'bd-e2e-schema', 'Schema migration e2e', 'open', 2, 'task',
                '2026-07-27T12:00:00Z', '2026-07-27T12:00:00Z'
             )",
        )
        .expect("seed issue");
        conn.execute("DROP TABLE gate_result_history")
            .expect("restore v14 table shape");
        conn.execute("PRAGMA user_version = 14").expect("stamp v14");
        conn.close().expect("close v14 fixture");
    }
    let source_bytes = fs::read(&db_path).expect("read v14 source bytes");

    // This shape has a reviewed lossless migration, including its DB-only
    // issue. Ordinary reads still must leave that upgrade for a write or an
    // explicit migration. Their warned JSONL view cannot show the local issue.
    for args in [
        vec!["list", "--json"],
        vec!["--no-auto-import", "--no-auto-flush", "list", "--json"],
    ] {
        let read_only = br_cmd(&root)
            .args(args)
            .output()
            .expect("read-only command spawned");
        assert!(
            read_only.status.success(),
            "a read-only command must fall back to the JSONL: {read_only:?}"
        );
        let warning = String::from_utf8_lossy(&read_only.stderr);
        assert!(
            warning.contains("schema 14")
                && warning.contains("reads issues.jsonl directly")
                && warning.contains("Database-only records remain in the original database"),
            "{warning}"
        );
        let listed = parse_trailing_json(&String::from_utf8_lossy(&read_only.stdout));
        assert!(
            listed["issues"].as_array().is_some_and(|issues| {
                issues.iter().all(|issue| issue["id"] != "bd-e2e-schema")
            })
        );
        assert_eq!(db_user_version(&db_path), 14);
        assert_eq!(fs::read(&db_path).unwrap(), source_bytes);
        assert!(!beads_dir.join(".br_recovery").exists());
    }

    let plan = br_cmd(&root)
        .args(["doctor", "migrate-schema", "plan", "--json"])
        .output()
        .expect("migration plan spawned");
    assert!(
        plan.status.success(),
        "migration plan failed: stdout={} stderr={}",
        String::from_utf8_lossy(&plan.stdout),
        String::from_utf8_lossy(&plan.stderr)
    );
    let plan_json = parse_trailing_json(&String::from_utf8_lossy(&plan.stdout));
    assert_eq!(
        plan_json["schema_version"],
        "br.doctor.schema_migration.plan.v1"
    );
    assert_eq!(plan_json["eligible"], true);
    assert_eq!(plan_json["from_version"], 14);
    assert_eq!(
        plan_json["to_version"],
        beads_rust::storage::schema::CURRENT_SCHEMA_VERSION
    );
    let token = plan_json["plan_token"]
        .as_str()
        .expect("plan token")
        .to_string();
    assert_eq!(
        db_user_version(&db_path),
        14,
        "planning must not migrate the live database"
    );

    let apply = br_cmd(&root)
        .args([
            "doctor",
            "migrate-schema",
            "apply",
            "--plan-token",
            &token,
            "--json",
        ])
        .output()
        .expect("migration apply spawned");
    assert!(
        apply.status.success(),
        "migration apply failed: stdout={} stderr={}",
        String::from_utf8_lossy(&apply.stdout),
        String::from_utf8_lossy(&apply.stderr)
    );
    let apply_json = parse_trailing_json(&String::from_utf8_lossy(&apply.stdout));
    assert_eq!(
        apply_json["schema_version"],
        "br.doctor.schema_migration.applied.v1"
    );
    let run_id = apply_json["run_id"]
        .as_str()
        .expect("migration run id")
        .to_string();
    assert_eq!(
        db_user_version(&db_path),
        i64::from(beads_rust::storage::schema::CURRENT_SCHEMA_VERSION)
    );
    let run_dir = root
        .join(".beads/.br_recovery/schema-migrations")
        .join(&run_id);
    assert!(run_dir.join("prepared.json").is_file());
    assert!(run_dir.join("applied.json").is_file());
    assert!(run_dir.join("before/beads.db").is_file());

    let list_after = br_cmd(&root)
        .args(["--no-auto-import", "--allow-stale", "list", "--json"])
        .output()
        .expect("post-migration list spawned");
    assert!(
        list_after.status.success(),
        "current canonical schema should open normally: stdout={} stderr={}",
        String::from_utf8_lossy(&list_after.stdout),
        String::from_utf8_lossy(&list_after.stderr)
    );
    let listed_after = parse_trailing_json(&String::from_utf8_lossy(&list_after.stdout));
    assert!(
        listed_after["issues"]
            .as_array()
            .is_some_and(|issues| { issues.iter().any(|issue| issue["id"] == "bd-e2e-schema") }),
        "the reviewed migration must retain the original database-only issue: {listed_after}"
    );

    let undo_plan = br_cmd(&root)
        .args([
            "doctor",
            "migrate-schema",
            "undo",
            &run_id,
            "--dry-run",
            "--json",
        ])
        .output()
        .expect("migration undo dry-run spawned");
    assert!(
        undo_plan.status.success(),
        "undo dry-run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&undo_plan.stdout),
        String::from_utf8_lossy(&undo_plan.stderr)
    );
    assert_eq!(
        db_user_version(&db_path),
        i64::from(beads_rust::storage::schema::CURRENT_SCHEMA_VERSION)
    );

    let undo = br_cmd(&root)
        .args(["doctor", "migrate-schema", "undo", &run_id, "--json"])
        .output()
        .expect("migration undo spawned");
    assert!(
        undo.status.success(),
        "migration undo failed: stdout={} stderr={}",
        String::from_utf8_lossy(&undo.stdout),
        String::from_utf8_lossy(&undo.stderr)
    );
    let undo_json = parse_trailing_json(&String::from_utf8_lossy(&undo.stdout));
    assert_eq!(
        undo_json["schema_version"],
        "br.doctor.schema_migration.undo.v1"
    );
    assert_eq!(undo_json["dry_run"], false);
    assert_eq!(db_user_version(&db_path), 14);
    assert_eq!(
        fs::read(&db_path).expect("read restored source"),
        source_bytes
    );
    assert!(run_dir.join("undone.json").is_file());
    let quarantine_entries = fs::read_dir(run_dir.join("undo-quarantine"))
        .expect("read undo quarantine")
        .count();
    assert_eq!(
        quarantine_entries, 1,
        "undo must retain exactly one displaced applied-state directory"
    );
}

// ---------------------------------------------------------------------------
// `br doctor explain` is a real command (beads_rust-v7o2.3): it resolves a
// finding id or check name through the registry, re-runs the flat checks
// against the workspace, and names the fixer that addresses the finding.
// ---------------------------------------------------------------------------

#[test]
fn doctor_explain_reports_live_observation_and_fixers() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    let init = br_cmd(&root).args(["init"]).output().expect("init spawned");
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    // A finding id with a registered fixer (gitignore repair).
    let out = br_cmd(&root)
        .args([
            "doctor",
            "explain",
            "fm-configs-gitignore-leaking-beads",
            "--json",
        ])
        .output()
        .expect("explain spawned");
    assert!(
        out.status.success(),
        "explain should exit 0; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let env = parse_trailing_json(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(env["schema_version"], "br.doctor.explain.v1");
    assert_eq!(env["finding_id"], "fm-configs-gitignore-leaking-beads");
    assert!(env["check_name"].is_string(), "check_name missing: {env}");
    let status = env["observed_status"].as_str().expect("observed_status");
    assert!(
        ["ok", "warn", "error", "not_observed"].contains(&status),
        "unexpected observed_status {status}: {env}"
    );
    assert!(env["observed_at"].is_string());
    let fixers = env["fixers"].as_array().expect("fixers array");
    assert!(
        fixers.iter().any(|f| f["id"] == "doctor.gitignore_repair"),
        "gitignore fixer must be listed: {env}"
    );
    assert!(
        fixers[0]["dry_run_command"]
            .as_str()
            .is_some_and(|c| c.starts_with("br doctor --repair --dry-run --only ")),
        "dry-run command shape: {env}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("stub"),
        "explain must no longer be a stub"
    );

    // A check name resolves the same way, and text mode renders the same fields.
    let by_name = br_cmd(&root)
        .args(["doctor", "explain", "base_jsonl"])
        .output()
        .expect("explain by name spawned");
    assert!(by_name.status.success());
    let text = String::from_utf8_lossy(&by_name.stdout);
    assert!(
        text.contains("fm-state_files-base-jsonl-missing-or-stale (base_jsonl)"),
        "{text}"
    );
    assert!(text.contains("observed  :"), "{text}");
}

#[test]
fn doctor_explain_unknown_id_exits_4_with_suggestions_and_list_enumerates() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();
    br_cmd(&root).args(["init"]).output().expect("init spawned");

    let out = br_cmd(&root)
        .args(["doctor", "explain", "fm-state-files-base-jsonl"])
        .output()
        .expect("explain spawned");
    assert_eq!(
        out.status.code(),
        Some(4),
        "unknown ids are a validation error"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("nearest:"),
        "must suggest nearest ids: {stderr}"
    );
    assert!(
        stderr.contains("fm-state_files-base-jsonl-missing-or-stale"),
        "suggestion must include the closest id: {stderr}"
    );

    let list = br_cmd(&root)
        .args(["doctor", "explain", "--list", "--json"])
        .output()
        .expect("explain --list spawned");
    assert!(list.status.success());
    let env = parse_trailing_json(&String::from_utf8_lossy(&list.stdout));
    let findings = env["findings"].as_array().expect("findings array");
    assert!(
        findings.len() >= 40,
        "registry should be large: {}",
        findings.len()
    );
    assert!(
        findings
            .iter()
            .any(|f| f["finding_id"] == "fm-state_files-base-jsonl-missing-or-stale")
    );
}

#[test]
fn doctor_capabilities_command_filter_narrows_the_envelope() {
    let tmp = isolated_tempdir();
    let root = tmp.path().to_path_buf();

    let out = br_cmd(&root)
        .args([
            "doctor",
            "capabilities",
            "--format",
            "json",
            "--command",
            "gitignore",
        ])
        .output()
        .expect("capabilities spawned");
    assert!(out.status.success());
    let env = parse_trailing_json(&String::from_utf8_lossy(&out.stdout));
    let fixers = env["fixers"].as_array().expect("fixers");
    let detectors = env["detectors"].as_array().expect("detectors");
    assert!(
        !fixers.is_empty() && !detectors.is_empty(),
        "filter must keep gitignore rows: {env}"
    );
    for fixer in fixers {
        let id = fixer["id"].as_str().unwrap_or_default();
        let mentions = fixer["addressed_findings"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .any(|i| i.as_str().unwrap_or_default().contains("gitignore"))
            })
            .unwrap_or(false)
            || fixer["filter_ids"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .any(|i| i.as_str().unwrap_or_default().contains("gitignore"))
                })
                .unwrap_or(false);
        assert!(
            id.contains("gitignore") || mentions,
            "unfiltered fixer leaked: {fixer}"
        );
    }
    for detector in detectors {
        assert!(
            detector["id"]
                .as_str()
                .unwrap_or_default()
                .contains("gitignore"),
            "unfiltered detector leaked: {detector}"
        );
    }
    // Exit codes and write scopes are contract, not filtered rows.
    assert!(
        env["exit_codes"]
            .as_array()
            .is_some_and(|codes| codes.len() >= 11)
    );
}

/// `br doctor --selftest` drives this binary through a full lifecycle in a
/// throwaway workspace: exit 0 with a receipt whose every step passed, the
/// caller's workspace byte-identical afterwards, the temp workspace removed
/// (kept under `--selftest-dir` with `--keep`), and an unwritable
/// `--selftest-dir` reported as a validation error rather than a panic.
#[test]
fn doctor_selftest_runs_lifecycle_in_throwaway_workspace() {
    let temp = isolated_tempdir();
    let root = temp.path();
    br_init(root);
    let before = hash_workspace(root);

    let out = br_cmd(root)
        .args(["doctor", "--selftest", "--json"])
        .output()
        .expect("spawn selftest");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "selftest failed: status={:?}\nstdout={stdout}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: Value =
        serde_json::from_slice(&out.stdout).expect("whole successful selftest stdout must be JSON");
    assert_eq!(receipt["schema_version"], "br.doctor.selftest.v1");
    assert_eq!(receipt["ok"], true);
    let steps = receipt["steps"].as_array().expect("steps array");
    assert!(
        steps.len() >= 30,
        "expected a full lifecycle, got {} steps",
        steps.len()
    );
    let failed: Vec<_> = steps
        .iter()
        .filter(|step| step["ok"] != true)
        .map(|step| step["name"].clone())
        .collect();
    assert!(failed.is_empty(), "failed steps: {failed:?}");
    assert_eq!(receipt["platform"]["os"], std::env::consts::OS);
    assert!(receipt["fs"]["rename_noreplace"].as_str().is_some());
    let workspace = receipt["workspace"].as_str().expect("workspace path");
    assert!(
        !Path::new(workspace).exists(),
        "throwaway workspace should be removed: {workspace}"
    );
    assert_eq!(receipt["kept"], false);
    assert_eq!(
        hash_workspace(root),
        before,
        "selftest must not touch the caller's .beads"
    );

    // --keep leaves the workspace behind, under --selftest-dir when given.
    let keep_dir = isolated_tempdir();
    let kept = br_cmd(root)
        .args(["doctor", "--selftest", "--keep", "--selftest-dir"])
        .arg(keep_dir.path())
        .arg("--json")
        .output()
        .expect("spawn selftest --keep");
    assert!(
        kept.status.success(),
        "{}",
        String::from_utf8_lossy(&kept.stderr)
    );
    let kept_receipt: Value = serde_json::from_slice(&kept.stdout)
        .expect("whole successful kept selftest stdout must be JSON");
    let kept_path = PathBuf::from(kept_receipt["workspace"].as_str().expect("kept path"));
    assert!(
        kept_path.starts_with(keep_dir.path())
            && kept_path.join(".beads").join("beads.db").is_file(),
        "kept workspace: {}",
        kept_path.display()
    );

    // Text mode prints one line per step and a summary line.
    let text = br_cmd(root)
        .args(["doctor", "--selftest"])
        .output()
        .expect("spawn selftest text");
    assert!(text.status.success());
    let text_out = String::from_utf8_lossy(&text.stdout);
    assert!(
        text_out.contains("ok   init") && text_out.contains("selftest ok:"),
        "text output: {text_out}"
    );

    // An unusable --selftest-dir is a clear error, not a panic.
    let missing = root.join("no-such-dir");
    let bad = br_cmd(root)
        .args(["doctor", "--selftest", "--selftest-dir"])
        .arg(&missing)
        .arg("--json")
        .output()
        .expect("spawn selftest bad dir");
    assert_eq!(
        bad.status.code(),
        Some(4),
        "stderr: {}",
        String::from_utf8_lossy(&bad.stderr)
    );
    let err = parse_trailing_json(&String::from_utf8_lossy(&bad.stdout));
    assert!(
        err["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("throwaway workspace")),
        "error: {err}"
    );
}

/// Read every member of a `.tar.gz` bundle as (name, bytes).
fn read_bundle(path: &Path) -> BTreeMap<String, Vec<u8>> {
    use std::io::Read;
    let file = fs::File::open(path).expect("open bundle");
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut members = BTreeMap::new();
    for entry in archive.entries().expect("bundle entries") {
        let mut entry = entry.expect("bundle entry");
        let name = entry
            .path()
            .expect("member path")
            .to_string_lossy()
            .into_owned();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).expect("read member");
        members.insert(name, bytes);
    }
    members
}

/// `br doctor --bundle` writes the incident-evidence archive the health
/// contract promises: command captures, listings, family hashes, the
/// read-only table dumps, and redacted copies; database bytes and
/// `issues.jsonl` only on request; never overwrites an existing file.
#[test]
#[allow(clippy::too_many_lines)]
fn doctor_bundle_captures_evidence_with_redaction_and_opt_in_payloads() {
    let temp = isolated_tempdir();
    let cwd = temp.path();
    br_init(cwd);
    let created = br_cmd(cwd)
        .args([
            "create",
            "Bundle fixture",
            "--description",
            "owner alice@example.com will review",
            "--json",
        ])
        .output()
        .expect("create issue");
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );

    let bundle_path = cwd.join("incident.tar.gz");
    let out = br_cmd(cwd)
        .args(["doctor", "--bundle"])
        .arg(&bundle_path)
        .arg("--json")
        .output()
        .expect("doctor --bundle");
    assert!(
        out.status.success(),
        "doctor --bundle failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: Value = serde_json::from_slice(&out.stdout).expect("bundle receipt json");
    assert_eq!(receipt["schema"], "br.doctor.bundle.v1", "{receipt}");
    assert_eq!(receipt["include_db"], false);
    assert_eq!(receipt["include_jsonl"], false);

    let members = read_bundle(&bundle_path);
    for expected in [
        "manifest.json",
        "version.txt",
        "doctor.json",
        "doctor-repair-dry-run.json",
        "health.json",
        "sync-status.json",
        "where.json",
        "config-list.txt",
        "listings.json",
        "db-family.json",
        "db-dump.json",
        "metadata.json",
        "config.yaml",
        "issues.jsonl.summary.json",
    ] {
        assert!(
            members.contains_key(expected),
            "bundle lacks {expected}: {:?}",
            members.keys().collect::<Vec<_>>()
        );
    }
    assert!(
        !members.contains_key("issues.jsonl")
            && !members.keys().any(|name| name.starts_with("db/")),
        "payloads must be opt-in: {:?}",
        members.keys().collect::<Vec<_>>()
    );
    let manifest: Value = serde_json::from_slice(&members["manifest.json"]).expect("manifest json");
    assert_eq!(manifest["schema"], "br.doctor.bundle.v1");
    assert!(manifest["engine"]["name"].is_string(), "{manifest}");
    let doctor_exit = manifest["members"]
        .as_array()
        .expect("manifest members")
        .iter()
        .find(|member| member["name"] == "doctor.json")
        .and_then(|member| member["exit_code"].as_i64());
    assert_eq!(doctor_exit, Some(0), "{manifest}");
    let dump: Value = serde_json::from_slice(&members["db-dump.json"]).expect("db-dump json");
    assert_eq!(dump["opened"], true, "{dump}");
    assert!(
        dump["sqlite_master"]["rows"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["name"] == "issues")),
        "{dump}"
    );
    assert!(
        dump["recent_events"]["rows"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "{dump}"
    );
    let family: Value = serde_json::from_slice(&members["db-family.json"]).expect("family json");
    let main_db = &family["members"][0];
    assert_eq!(main_db["name"], "beads.db");
    assert_eq!(main_db["present"], true);
    assert!(
        main_db["sha256"]
            .as_str()
            .is_some_and(|hex| hex.len() == 64)
    );
    for (name, bytes) in &members {
        if name.starts_with("db/") {
            continue;
        }
        let text = String::from_utf8_lossy(bytes);
        assert!(
            !text.contains("alice@example.com"),
            "{name} leaks an e-mail address"
        );
    }

    // Refuses to overwrite.
    let again = br_cmd(cwd)
        .args(["doctor", "--bundle"])
        .arg(&bundle_path)
        .output()
        .expect("second bundle");
    assert!(
        !again.status.success(),
        "existing bundle must not be overwritten"
    );

    // Opt-in payloads: the JSONL is attached redacted, the database bytes verbatim.
    let full_path = cwd.join("incident-full.tar.gz");
    let full = br_cmd(cwd)
        .args(["doctor", "--bundle"])
        .arg(&full_path)
        .args(["--include-db", "--include-jsonl", "--json"])
        .output()
        .expect("doctor --bundle --include-db --include-jsonl");
    assert!(
        full.status.success(),
        "{}",
        String::from_utf8_lossy(&full.stderr)
    );
    let full_members = read_bundle(&full_path);
    let jsonl = String::from_utf8_lossy(&full_members["issues.jsonl"]);
    assert!(
        jsonl.contains("<redacted-email>") && !jsonl.contains("alice@example.com"),
        "{jsonl}"
    );
    assert!(
        full_members.contains_key("db/beads.db"),
        "{:?}",
        full_members.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        full_members["db/beads.db"],
        fs::read(cwd.join(".beads").join("beads.db")).expect("read live db"),
        "--include-db must attach the database bytes verbatim"
    );
}

/// A database whose timestamps keep changing while doctor copies it was not
/// inspected at all; doctor must not report that as corruption (#664).
#[test]
fn doctor_does_not_call_a_timestamp_change_database_corruption() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, SystemTime};

    let tmp = isolated_tempdir();
    let ws = tmp.path();
    br_init(ws);
    let db = ws.join(".beads/beads.db");
    let before = fs::read(&db).expect("read db");

    let stop = Arc::new(AtomicBool::new(false));
    let toucher = {
        let stop = Arc::clone(&stop);
        let db = db.clone();
        std::thread::spawn(move || {
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&db)
                .expect("open db to set its timestamp");
            let mut tick = 0;
            while !stop.load(Ordering::Relaxed) {
                tick += 1;
                file.set_modified(
                    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + tick),
                )
                .expect("set db timestamp");
                std::thread::sleep(Duration::from_micros(200));
            }
        })
    };
    let out = br_cmd(ws)
        .args(["doctor", "--json"])
        .output()
        .expect("br doctor spawned");
    stop.store(true, Ordering::Relaxed);
    toucher.join().expect("timestamp thread");

    assert_eq!(
        fs::read(&db).expect("re-read db"),
        before,
        "only timestamps changed"
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
        panic!(
            "doctor --json output did not parse ({err}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    let anomalies = report["reliability_audit"]["anomalies"]
        .as_array()
        .expect("anomaly list");
    assert!(
        !anomalies
            .iter()
            .any(|anomaly| anomaly["code"] == "database_corrupt"),
        "a timestamp change is not corruption: {report}"
    );
}
