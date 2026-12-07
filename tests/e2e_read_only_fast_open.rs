//! E2E coverage for CLI read-only fast-open behavior.
//!
//! These tests compare reads with the fast-open optimization enabled and
//! disabled, then prove both retain their observational intent while another
//! process holds `.beads/.write.lock`.

mod common;

use beads_rust::franken_sync::{Connection, SqliteValue};
use common::cli::{
    BrRun, BrWorkspace, extract_json_payload, parse_created_id, run_br, run_br_with_env,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use walkdir::WalkDir;

const DISABLE_FAST_OPEN_ENV: (&str, &str) = ("BR_DISABLE_READ_ONLY_FAST_OPEN", "1");

struct SeededWorkspace {
    workspace: BrWorkspace,
    blocker_id: String,
    blocked_id: String,
}

#[derive(Clone, Copy)]
enum CompareMode {
    Exact,
    JsonWithoutKeys(&'static [&'static str]),
}

struct MatrixCommand {
    label: &'static str,
    args: Vec<String>,
    compare_mode: CompareMode,
}

fn assert_success(run: &BrRun, label: &str) {
    assert!(
        run.status.success(),
        "{label} failed\nstdout:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );
}

fn run_success(workspace: &BrWorkspace, args: &[&str], label: &str) -> BrRun {
    let run = run_br(workspace, args.iter().copied(), label);
    assert_success(&run, label);
    run
}

fn create_issue(workspace: &BrWorkspace, args: &[&str], label: &str) -> String {
    parse_created_id(&run_success(workspace, args, label).stdout)
}

fn seed_workspace() -> SeededWorkspace {
    let workspace = BrWorkspace::new();

    run_success(&workspace, &["init"], "init");
    let epic_id = create_issue(
        &workspace,
        &[
            "create",
            "Fast-open roadmap epic",
            "-p",
            "0",
            "--type",
            "epic",
            "-l",
            "roadmap,fast-open",
        ],
        "create_epic",
    );
    let blocker_id = create_issue(
        &workspace,
        &[
            "create",
            "Fast-open blocker issue",
            "-p",
            "1",
            "--type",
            "bug",
            "-l",
            "backend,fast-open",
        ],
        "create_blocker",
    );
    let blocked_id = create_issue(
        &workspace,
        &[
            "create",
            "Fast-open blocked issue",
            "-p",
            "2",
            "--type",
            "task",
            "-l",
            "backend",
            "--parent",
            &epic_id,
        ],
        "create_blocked",
    );
    create_issue(
        &workspace,
        &[
            "create",
            "Fast-open ready issue",
            "-p",
            "0",
            "--type",
            "feature",
            "-l",
            "ready,fast-open",
            "--parent",
            &epic_id,
        ],
        "create_ready",
    );
    run_success(
        &workspace,
        &[
            "comments",
            "add",
            &blocker_id,
            "--author",
            "fast-open-test",
            "Snapshot matrix comment",
        ],
        "add_comment",
    );
    run_success(
        &workspace,
        &["dep", "add", &blocked_id, &blocker_id],
        "dep_add",
    );
    run_success(
        &workspace,
        &["query", "save", "fast-open-p1", "--priority", "1"],
        "query_save",
    );
    run_success(
        &workspace,
        &["sync", "--flush-only", "--json"],
        "sync_flush",
    );

    SeededWorkspace {
        workspace,
        blocker_id,
        blocked_id,
    }
}

fn matrix_commands(seed: &SeededWorkspace) -> Vec<MatrixCommand> {
    let mut commands = Vec::new();
    commands.extend(core_read_commands(seed));
    commands.extend(status_and_report_commands());
    commands.extend(relation_and_query_commands(seed));
    commands
}

fn core_read_commands(seed: &SeededWorkspace) -> Vec<MatrixCommand> {
    vec![
        exact_command("list_json", strings(["list", "--json", "--limit", "5"])),
        exact_command(
            "show_json",
            vec![
                "show".into(),
                seed.blocker_id.clone(),
                "--format".into(),
                "json".into(),
            ],
        ),
        exact_command(
            "search_json",
            strings(["search", "Fast-open", "--format", "json", "--limit", "5"]),
        ),
        exact_command("ready_json", strings(["ready", "--json", "--limit", "5"])),
        normalized_json_command(
            "scheduler_json",
            strings([
                "scheduler",
                "--json",
                "--limit",
                "5",
                "--candidate-limit",
                "10",
            ]),
            &["generated_at"],
        ),
        exact_command(
            "blocked_json",
            strings(["blocked", "--json", "--limit", "5"]),
        ),
    ]
}

fn status_and_report_commands() -> Vec<MatrixCommand> {
    vec![
        exact_command("count_json", strings(["count", "--json"])),
        exact_command(
            "count_by_label_json",
            strings(["count", "--by", "label", "--json"]),
        ),
        normalized_json_command(
            "coordination_status_json",
            strings(["coordination", "status", "--json"]),
            &["generated_at"],
        ),
        exact_command("stale_json", strings(["stale", "--days", "0", "--json"])),
        exact_command("lint_json", strings(["lint", "--json"])),
        exact_command("sync_status_json", strings(["sync", "--status", "--json"])),
        exact_command(
            "sync_reconcile_dry_run_json",
            strings(["sync", "--reconcile", "--dry-run", "--json"]),
        ),
        exact_command(
            "stats_no_activity_json",
            strings(["stats", "--no-activity", "--json"]),
        ),
        exact_command(
            "status_no_activity_json",
            strings(["status", "--no-activity", "--json"]),
        ),
        normalized_json_command(
            "changelog_robot",
            strings(["changelog", "--since", "2100-01-01", "--robot"]),
            &["until"],
        ),
        exact_command(
            "graph_all_compact",
            strings(["graph", "--all", "--compact"]),
        ),
        exact_command("orphans_robot", strings(["orphans", "--robot"])),
    ]
}

fn relation_and_query_commands(seed: &SeededWorkspace) -> Vec<MatrixCommand> {
    vec![
        exact_command(
            "comments_json",
            vec![
                "comments".into(),
                "list".into(),
                seed.blocker_id.clone(),
                "--json".into(),
            ],
        ),
        exact_command(
            "comments_shorthand_json",
            vec!["comments".into(), seed.blocker_id.clone(), "--json".into()],
        ),
        exact_command("epic_status_json", strings(["epic", "status", "--json"])),
        exact_command("label_list_unique", strings(["label", "list"])),
        exact_command(
            "label_list_all_json",
            strings(["label", "list-all", "--json"]),
        ),
        exact_command(
            "dep_list_json",
            vec![
                "dep".into(),
                "list".into(),
                seed.blocked_id.clone(),
                "--format".into(),
                "json".into(),
            ],
        ),
        exact_command(
            "dep_tree_json",
            vec![
                "dep".into(),
                "tree".into(),
                seed.blocked_id.clone(),
                "--json".into(),
            ],
        ),
        exact_command("dep_cycles_json", strings(["dep", "cycles", "--json"])),
        exact_command(
            "query_run_json",
            strings(["query", "run", "fast-open-p1", "--format", "json"]),
        ),
        exact_command("query_list_json", strings(["query", "list", "--json"])),
    ]
}

fn exact_command(label: &'static str, args: Vec<String>) -> MatrixCommand {
    MatrixCommand {
        label,
        args,
        compare_mode: CompareMode::Exact,
    }
}

fn normalized_json_command(
    label: &'static str,
    args: Vec<String>,
    ignored_keys: &'static [&'static str],
) -> MatrixCommand {
    MatrixCommand {
        label,
        args,
        compare_mode: CompareMode::JsonWithoutKeys(ignored_keys),
    }
}

fn strings<const N: usize>(values: [&str; N]) -> Vec<String> {
    values.into_iter().map(str::to_string).collect()
}

#[derive(Debug, PartialEq, Eq)]
struct RegularFileEvidence {
    size_bytes: usize,
    sha256: String,
    readonly: bool,
    #[cfg(unix)]
    unix_mode: u32,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut encoded, "{byte:02x}").expect("writing to a String cannot fail");
    }
    encoded
}

fn regular_file_evidence(root: &Path) -> BTreeMap<String, RegularFileEvidence> {
    let mut evidence = BTreeMap::new();
    for entry in WalkDir::new(root).sort_by_file_name() {
        let entry = entry.unwrap_or_else(|error| {
            panic!("walk {} for fast-open evidence: {error}", root.display())
        });
        if !entry.file_type().is_file() {
            continue;
        }

        let relative = entry
            .path()
            .strip_prefix(root)
            .expect("walked path stays below evidence root")
            .to_string_lossy()
            .into_owned();
        let bytes = fs::read(entry.path()).unwrap_or_else(|error| {
            panic!(
                "read {} for fast-open evidence: {error}",
                entry.path().display()
            )
        });
        let metadata = entry.metadata().unwrap_or_else(|error| {
            panic!(
                "stat {} for fast-open evidence: {error}",
                entry.path().display()
            )
        });
        let prior = evidence.insert(
            relative,
            RegularFileEvidence {
                size_bytes: bytes.len(),
                sha256: sha256_hex(&bytes),
                readonly: metadata.permissions().readonly(),
                #[cfg(unix)]
                unix_mode: metadata.permissions().mode(),
            },
        );
        assert!(prior.is_none(), "walk returned a duplicate evidence path");
    }
    evidence
}

fn run_command(workspace: &BrWorkspace, command: &MatrixCommand, disable_fast_open: bool) -> BrRun {
    if disable_fast_open {
        return run_br_with_env(
            workspace,
            command.args.iter().map(String::as_str),
            [DISABLE_FAST_OPEN_ENV],
            &format!("{}_conservative", command.label),
        );
    }

    // Default reads may check JSONL freshness, but neither optimization mode
    // may import or refresh the persistent database while executing a read.
    run_br(
        workspace,
        command.args.iter().map(String::as_str),
        &format!("{}_fast", command.label),
    )
}

fn assert_outputs_match(command: &MatrixCommand, fast: &BrRun, conservative: &BrRun) {
    match command.compare_mode {
        CompareMode::Exact => assert_eq!(
            fast.stdout, conservative.stdout,
            "{} stdout changed when read-only fast-open was disabled",
            command.label
        ),
        CompareMode::JsonWithoutKeys(keys) => {
            let mut fast_json: Value = serde_json::from_str(&fast.stdout).unwrap_or_else(|err| {
                panic!("{} fast-open stdout is not JSON: {err}", command.label)
            });
            let mut conservative_json: Value = serde_json::from_str(&conservative.stdout)
                .unwrap_or_else(|err| {
                    panic!("{} conservative stdout is not JSON: {err}", command.label)
                });

            remove_json_keys(&mut fast_json, keys);
            remove_json_keys(&mut conservative_json, keys);

            assert_eq!(
                fast_json, conservative_json,
                "{} normalized JSON changed when read-only fast-open was disabled",
                command.label
            );
        }
    }
}

fn remove_json_keys(value: &mut Value, ignored_keys: &[&str]) {
    match value {
        Value::Object(object) => {
            for key in ignored_keys {
                object.remove(*key);
            }
            for nested in object.values_mut() {
                remove_json_keys(nested, ignored_keys);
            }
        }
        Value::Array(items) => {
            for item in items {
                remove_json_keys(item, ignored_keys);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

#[test]
fn cli_read_only_fast_open_matrix_matches_conservative_outputs() {
    let _log = common::test_log("cli_read_only_fast_open_matrix_matches_conservative_outputs");
    let seed = seed_workspace();

    for command in matrix_commands(&seed) {
        let conservative = run_command(&seed.workspace, &command, true);
        assert_success(&conservative, command.label);

        let fast = run_command(&seed.workspace, &command, false);
        assert_success(&fast, command.label);

        assert_outputs_match(&command, &fast, &conservative);
    }
}

#[test]
fn cli_read_only_fast_open_matrix_bypasses_held_write_lock() {
    let _log = common::test_log("cli_read_only_fast_open_matrix_bypasses_held_write_lock");
    let seed = seed_workspace();
    let lock_path = seed.workspace.root.join(".beads/.write.lock");
    let write_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .expect("open write lock");
    write_lock.lock().expect("hold write lock");
    let beads_dir = seed.workspace.root.join(".beads");
    let before = regular_file_evidence(&beads_dir);

    for command in matrix_commands(&seed) {
        let fast = run_command(&seed.workspace, &command, false);
        assert_success(&fast, command.label);
        let conservative = run_command(&seed.workspace, &command, true);
        assert_success(&conservative, command.label);
        assert_outputs_match(&command, &fast, &conservative);
    }

    assert_eq!(
        regular_file_evidence(&beads_dir),
        before,
        "read-only matrix changed file bytes or modes under .beads"
    );

    // Disabling an optimization must not revoke the command's read intent.
    // An explicit short timeout cannot make it queue behind this writer.
    let conservative = run_command(
        &seed.workspace,
        &exact_command(
            "list_json_conservative_short_timeout",
            strings(["--lock-timeout", "50", "list", "--json", "--limit", "1"]),
        ),
        true,
    );
    assert_success(&conservative, "read intent with fast-open disabled");
    assert_eq!(regular_file_evidence(&beads_dir), before);
}

#[test]
fn cli_read_only_fast_open_fails_when_the_authoritative_jsonl_probe_fails() {
    let _log =
        common::test_log("cli_read_only_fast_open_fails_when_the_authoritative_jsonl_probe_fails");
    let seed = seed_workspace();
    let jsonl_path = seed.workspace.root.join(".beads/issues.jsonl");
    let preserved_jsonl_path = seed.workspace.root.join(".beads/issues.preserved.jsonl");
    fs::rename(&jsonl_path, &preserved_jsonl_path).expect("preserve regular JSONL fixture");
    fs::create_dir(&jsonl_path).expect("plant a non-regular JSONL path");

    let run = run_br(&seed.workspace, ["list", "--json"], "fast_probe_error");
    assert!(
        !run.status.success(),
        "an authoritative JSONL probe error must fail instead of serving stale DB state\nstdout:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );
    let combined = format!("{} {}", run.stdout, run.stderr).to_ascii_lowercase();
    assert!(
        combined.contains("jsonl") || combined.contains("sync path"),
        "probe failure should identify the rejected JSONL path: {combined}"
    );
}

#[test]
fn cli_read_only_open_refuses_incomplete_schema_before_importing_newer_jsonl() {
    let _log = common::test_log(
        "cli_read_only_open_refuses_incomplete_schema_before_importing_newer_jsonl",
    );
    let workspace = BrWorkspace::new();
    run_success(&workspace, &["init"], "init");
    let issue_id = create_issue(
        &workspace,
        &["create", "Database-side title"],
        "create_issue",
    );

    let db_path = workspace.root.join(".beads/beads.db");
    let connection =
        Connection::open(db_path.to_string_lossy().into_owned()).expect("open database fixture");
    connection
        .execute("DROP TABLE capacity_occupancy")
        .expect("make the current-version runtime schema incomplete");
    connection.close().expect("close database fixture");

    let jsonl_path = workspace.root.join(".beads/issues.jsonl");
    let contents = fs::read_to_string(&jsonl_path).expect("read current JSONL");
    let rewritten = contents
        .lines()
        .map(|line| {
            let mut issue: Value = serde_json::from_str(line).expect("parse JSONL issue");
            if issue["id"].as_str() == Some(issue_id.as_str()) {
                issue["title"] = Value::String("JSONL-side title".to_string());
                issue["updated_at"] = Value::String("2099-01-01T00:00:00Z".to_string());
                issue["content_hash"] = Value::Null;
            }
            serde_json::to_string(&issue).expect("serialize JSONL issue")
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&jsonl_path, format!("{rewritten}\n")).expect("write newer JSONL");
    let before = regular_file_evidence(&workspace.root.join(".beads"));

    let run = run_br(
        &workspace,
        ["--lock-timeout", "50", "list", "--json"],
        "refuse_incomplete_schema",
    );
    assert!(
        !run.status.success(),
        "ordinary reads must refuse an incomplete runtime schema before recovery or import\nstdout:\n{}\nstderr:\n{}",
        run.stdout,
        run.stderr
    );
    assert!(
        format!("{} {}", run.stdout, run.stderr)
            .to_ascii_lowercase()
            .contains("schema"),
        "{} {}",
        run.stdout,
        run.stderr
    );
    assert_eq!(
        regular_file_evidence(&workspace.root.join(".beads")),
        before
    );
    assert!(!workspace.root.join(".beads/.br_recovery").exists());
}

fn query_private_copy(db: &Path, sql: &str) -> Vec<Vec<SqliteValue>> {
    let scratch = tempfile::tempdir().unwrap();
    let copy = scratch.path().join("copy.db");
    fs::copy(db, &copy).unwrap();
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    if wal.exists() {
        fs::copy(wal, scratch.path().join("copy.db-wal")).unwrap();
    }
    let connection = Connection::open(copy.to_string_lossy().into_owned()).unwrap();
    let rows = connection
        .query(sql)
        .unwrap()
        .iter()
        .map(|row| row.values().to_vec())
        .collect();
    connection.close().unwrap();
    rows
}

#[test]
#[allow(clippy::too_many_lines)]
fn gh585_current_schema_read_cannot_import_or_enter_generic_anomaly_recovery() {
    let workspace = BrWorkspace::new();
    run_success(
        &workspace,
        &["init", "--prefix", "guard"],
        "init_authority_guard",
    );
    let issue_id = create_issue(
        &workspace,
        &["create", "Original local history"],
        "seed_guard",
    );
    let db = workspace.root.join(".beads/beads.db");
    let connection = Connection::open(db.to_string_lossy().into_owned()).unwrap();
    for sql in [
        // Duplicate keys trigger the generic writable-open anomaly recovery.
        // A read must never attempt that writable open, even when JSONL
        // changed. These authoritative records stay in the original tracker.
        "INSERT INTO config (key, value) VALUES ('issue_prefix', 'guard')",
        "INSERT INTO config (key, value) VALUES ('compact_model', 'operator-model')",
        "INSERT INTO metadata (key, value) VALUES ('operator_checkpoint', 'first authority')",
        "INSERT INTO metadata (key, value) VALUES ('operator_checkpoint', 'second authority')",
        "CREATE TABLE operator_state (payload BLOB NOT NULL)",
        "INSERT INTO operator_state VALUES (X'0001FF7F')",
    ] {
        connection.execute(sql).unwrap();
    }
    connection.close().unwrap();
    let events = query_private_copy(&db, "SELECT * FROM events ORDER BY id");
    assert!(!events.is_empty(), "the test must have history to lose");
    let issues = query_private_copy(&db, "SELECT * FROM issues ORDER BY id");
    let config = query_private_copy(&db, "SELECT key, value FROM config ORDER BY rowid");
    assert_eq!(
        config
            .iter()
            .filter(|row| row[0].as_text() == Some("issue_prefix"))
            .count(),
        2
    );
    let operator = query_private_copy(&db, "SELECT * FROM operator_state ORDER BY rowid");
    let metadata_sql =
        "SELECT key, value FROM metadata WHERE key = 'operator_checkpoint' ORDER BY rowid";
    let metadata = query_private_copy(&db, metadata_sql);
    assert_eq!(metadata.len(), 2);

    let jsonl = workspace.root.join(".beads/issues.jsonl");
    let rewritten: Vec<String> = fs::read_to_string(&jsonl)
        .unwrap()
        .lines()
        .map(|line| {
            let mut issue: Value = serde_json::from_str(line).unwrap();
            if issue["id"].as_str() == Some(issue_id.as_str()) {
                issue["title"] = json!("Incoming JSONL revision without database history");
                issue["updated_at"] = json!("2099-01-01T00:00:00Z");
                issue["content_hash"] = Value::Null;
            }
            issue.to_string()
        })
        .collect();
    fs::write(&jsonl, format!("{}\n", rewritten.join("\n"))).unwrap();
    let export_before = fs::read(&jsonl).unwrap();
    let before = regular_file_evidence(&workspace.root.join(".beads"));
    for disable_fast_open in [false, true] {
        let result = run_command(
            &workspace,
            &exact_command(
                "guard_read_import_refusal",
                strings(["list", "--json", "--lock-timeout", "1000"]),
            ),
            disable_fast_open,
        );
        assert_eq!(result.status.code(), Some(6), "{result:?}");
        let error: Value =
            serde_json::from_str(&result.stdout).expect("actionable structured refusal");
        assert_eq!(error["error"]["code"], "SYNC_CONFLICT");
        assert!(
            error["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("br sync --import-only"))
        );
        assert_eq!(
            regular_file_evidence(&workspace.root.join(".beads")),
            before
        );
    }
    for opt_out in ["--allow-stale", "--no-auto-import"] {
        let original = run_br(
            &workspace,
            ["show", &issue_id, "--json", opt_out],
            "guard_explicit_original_read",
        );
        assert_success(&original, "explicit read of original database");
        let shown: Value = serde_json::from_str(&original.stdout).unwrap();
        assert_eq!(shown[0]["title"], "Original local history");
        assert_eq!(
            regular_file_evidence(&workspace.root.join(".beads")),
            before
        );
    }
    let after_events = query_private_copy(&db, "SELECT * FROM events ORDER BY id");
    assert_eq!(after_events, events, "read changed original audit history");
    assert_eq!(
        query_private_copy(&db, "SELECT * FROM issues ORDER BY id"),
        issues
    );
    assert_eq!(
        query_private_copy(&db, "SELECT key, value FROM config ORDER BY rowid"),
        config
    );
    assert_eq!(
        query_private_copy(&db, "SELECT * FROM operator_state ORDER BY rowid"),
        operator
    );
    assert_eq!(query_private_copy(&db, metadata_sql), metadata);
    assert_eq!(fs::read(jsonl).unwrap(), export_before);
    assert!(!workspace.root.join(".beads/.br_recovery").exists());
}

#[test]
fn gh585_explicit_previews_do_not_auto_import_or_flush() {
    let workspace = BrWorkspace::new();
    run_success(&workspace, &["init", "--prefix", "preview"], "init_preview");
    let id = create_issue(
        &workspace,
        &["create", "Original database title"],
        "seed_preview",
    );
    let jsonl_path = workspace.root.join(".beads/issues.jsonl");
    let rewritten = fs::read_to_string(&jsonl_path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut issue: Value = serde_json::from_str(line).unwrap();
            if issue["id"].as_str() == Some(id.as_str()) {
                issue["title"] = json!("Newer JSONL must remain unimported by previews");
                issue["updated_at"] = json!("2099-01-01T00:00:00Z");
                issue["content_hash"] = Value::Null;
            }
            issue.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&jsonl_path, format!("{rewritten}\n")).unwrap();
    let beads_dir = workspace.root.join(".beads");
    let before = regular_file_evidence(&beads_dir);
    for (index, command) in [
        vec!["create", "Proposed issue", "--dry-run", "--json"],
        vec!["delete", &id, "--dry-run", "--json"],
        vec!["delete", "--hard", "--dry-run", "--json"],
        vec!["epic", "close-eligible", "--dry-run", "--json"],
    ]
    .into_iter()
    .enumerate()
    {
        let preview = run_br(
            &workspace,
            command,
            &format!("gh585_current_preview_{index}"),
        );
        let output: Value =
            serde_json::from_str(&preview.stdout).expect("structured preview or refusal");
        if !preview.status.success() {
            let message = output["error"]["message"]
                .as_str()
                .expect("actionable freshness refusal");
            assert!(
                message.contains("Read-only")
                    && message.contains("import")
                    && message.contains("--no-auto-import"),
                "{message}"
            );
        }
        assert_eq!(
            regular_file_evidence(&beads_dir),
            before,
            "preview {index} changed durable state"
        );
    }
    assert_eq!(
        query_private_copy(&beads_dir.join("beads.db"), "SELECT title FROM issues"),
        vec![vec![SqliteValue::from("Original database title")]],
    );
    assert!(!beads_dir.join(".br_recovery").exists());
}

fn run_matrix_round(workspace: &BrWorkspace, commands: &[MatrixCommand], disable_fast_open: bool) {
    for command in commands {
        let run = run_command(workspace, command, disable_fast_open);
        assert_success(&run, command.label);
    }
}

fn duration_ns_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

#[test]
#[ignore = "perf probe for CLI read-only fast-open matrix evidence"]
fn cli_read_only_fast_open_matrix_perf_probe() {
    let seed = seed_workspace();
    let commands = matrix_commands(&seed);
    let rounds = 5_u32;

    let conservative_start = Instant::now();
    for _ in 0..rounds {
        run_matrix_round(&seed.workspace, &commands, true);
    }
    let conservative = conservative_start.elapsed();

    let fast_start = Instant::now();
    for _ in 0..rounds {
        run_matrix_round(&seed.workspace, &commands, false);
    }
    let fast = fast_start.elapsed();

    let conservative_ns = duration_ns_u64(conservative);
    let fast_ns = duration_ns_u64(fast);
    println!(
        "{}",
        json!({
            "commands": commands.iter().map(|command| command.label).collect::<Vec<_>>(),
            "rounds": rounds,
            "conservative_total_ns": conservative_ns,
            "fast_open_total_ns": fast_ns,
            "speedup_milli": conservative_ns.saturating_mul(1000) / fast_ns.max(1),
            "equality": "routine matrix test asserts byte-identical stdout per command",
        })
    );
}

const READ_ONLY_ENV: (&str, &str) = ("BR_READ_ONLY", "1");

/// Every regular file under the workspace except the harness's own logs.
fn workspace_evidence(workspace: &BrWorkspace) -> BTreeMap<String, RegularFileEvidence> {
    let mut evidence = regular_file_evidence(&workspace.root);
    evidence.retain(|path, _| !path.starts_with("logs"));
    evidence
}

fn run_read_only(workspace: &BrWorkspace, args: &[&str], label: &str) -> BrRun {
    run_br_with_env(workspace, args.iter().copied(), [READ_ONLY_ENV], label)
}

/// GitHub #615: under `BR_READ_ONLY` the reads of the fast-open matrix and the
/// read-only diagnostics still answer, and none changes a byte of the workspace.
#[test]
fn gh615_read_only_env_serves_reads_without_writing_the_workspace() {
    let seed = seed_workspace();
    let workspace = &seed.workspace;
    let before = workspace_evidence(workspace);
    let mut commands = matrix_commands(&seed);
    commands.extend([
        exact_command("info_json", strings(["info", "--json"])),
        exact_command("where", strings(["where"])),
        exact_command("config_list_json", strings(["config", "list", "--json"])),
        exact_command(
            "create_dry_run_json",
            strings(["create", "Preview", "--dry-run", "--json"]),
        ),
        exact_command("version", strings(["version"])),
        exact_command("sync_status_json", strings(["sync", "--status", "--json"])),
        exact_command(
            "sync_witness_json",
            strings(["sync", "--witness", "--json"]),
        ),
        exact_command("doctor_json", strings(["doctor", "--json"])),
    ]);
    for command in &commands {
        let args = command.args.iter().map(String::as_str).collect::<Vec<_>>();
        let run = run_read_only(workspace, &args, &format!("gh615_{}", command.label));
        // `doctor` exits 1 for any finding about this host; it must still run.
        if command.label != "doctor_json" {
            assert_success(&run, command.label);
        }
        assert!(
            !run.stdout.contains(READ_ONLY_ENV.0) && !run.stderr.contains(READ_ONLY_ENV.0),
            "{} was refused under {}:\n{}\n{}",
            command.label,
            READ_ONLY_ENV.0,
            run.stdout,
            run.stderr
        );
        assert_eq!(
            workspace_evidence(workspace),
            before,
            "{} changed the workspace under {}",
            command.label,
            READ_ONLY_ENV.0
        );
    }
}

/// GitHub #615: mutations are refused with a structured error before the
/// workspace is opened; an explicit "off" value restores normal behaviour.
#[test]
fn gh615_read_only_env_refuses_mutations_before_touching_the_workspace() {
    let seed = seed_workspace();
    let workspace = &seed.workspace;
    let blocker = seed.blocker_id.as_str();
    let blocked = seed.blocked_id.as_str();
    let before = workspace_evidence(workspace);
    let refused: Vec<Vec<&str>> = vec![
        vec!["create", "Refused under read-only", "--json"],
        vec!["update", blocker, "--status", "in_progress", "--json"],
        vec!["close", blocker, "--json"],
        vec!["dep", "add", blocker, blocked, "--json"],
        vec!["comments", "add", blocker, "refused", "--json"],
        vec!["sync", "--flush-only", "--json"],
        vec!["config", "set", "issue_prefix=other", "--json"],
        vec!["doctor", "--repair", "--json"],
        vec!["init", "--json"],
    ];
    for (index, args) in refused.iter().enumerate() {
        let run = run_read_only(workspace, args, &format!("gh615_refused_{index}"));
        assert!(!run.status.success(), "{args:?} ran under read-only");
        let output: Value = serde_json::from_str(&run.stdout).unwrap_or_else(|error| {
            panic!("{args:?}: structured refusal ({error}):\n{}", run.stdout)
        });
        let message = output["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(READ_ONLY_ENV.0), "{args:?}: {output}");
        assert_eq!(
            workspace_evidence(workspace),
            before,
            "{args:?} changed the workspace before its refusal"
        );
    }

    let allowed = run_br_with_env(
        workspace,
        ["create", "Allowed once the guard is off", "--json"],
        [(READ_ONLY_ENV.0, "0")],
        "gh615_guard_off_create",
    );
    assert_success(&allowed, "gh615_guard_off_create");
}

/// GitHub #615: `BR_READ_ONLY` implies `--no-auto-import`, so a read over a
/// newer `issues.jsonl` leaves the database exactly as it was.
#[test]
fn gh615_read_only_env_reads_do_not_import_a_newer_jsonl() {
    let workspace = BrWorkspace::new();
    run_success(&workspace, &["init", "--prefix", "ro"], "gh615_init");
    let id = create_issue(
        &workspace,
        &["create", "Original database title"],
        "gh615_seed",
    );
    let jsonl_path = workspace.root.join(".beads/issues.jsonl");
    let rewritten = fs::read_to_string(&jsonl_path)
        .unwrap()
        .lines()
        .map(|line| {
            let mut issue: Value = serde_json::from_str(line).unwrap();
            if issue["id"].as_str() == Some(id.as_str()) {
                issue["title"] = json!("Newer JSONL that a read-only run must not import");
                issue["updated_at"] = json!("2099-01-01T00:00:00Z");
                issue["content_hash"] = Value::Null;
            }
            issue.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&jsonl_path, format!("{rewritten}\n")).unwrap();
    let before = workspace_evidence(&workspace);

    for (label, args) in [
        ("gh615_stale_list", vec!["list", "--json"]),
        ("gh615_stale_show", vec!["show", id.as_str(), "--json"]),
        ("gh615_stale_ready", vec!["ready", "--json"]),
    ] {
        let run = run_read_only(&workspace, &args, label);
        assert_success(&run, label);
        assert_eq!(workspace_evidence(&workspace), before, "{label} wrote");
    }
    assert_eq!(
        query_private_copy(
            &workspace.root.join(".beads/beads.db"),
            "SELECT title FROM issues"
        ),
        vec![vec![SqliteValue::from("Original database title")]],
    );
}

/// JSONL bytes with one issue's title replaced.
fn jsonl_with_title(jsonl: &[u8], id: &str, title: &str) -> Vec<u8> {
    let lines = String::from_utf8_lossy(jsonl)
        .lines()
        .map(|line| {
            let mut issue: Value = serde_json::from_str(line).expect("parse JSONL issue");
            if issue["id"].as_str() == Some(id) {
                issue["title"] = json!(title);
            }
            issue.to_string()
        })
        .collect::<Vec<_>>();
    format!("{}\n", lines.join("\n")).into_bytes()
}

/// A writer publishes issues.jsonl and only then commits the hash that matches
/// it, holding the JSONL-family authority across both. A read that probes in
/// that window must wait for the writer and serve the settled family, not
/// refuse with "requires import". It still refuses when JSONL is newer after
/// the writer is gone, and reports the held lock when the writer outlives
/// `--lock-timeout`. None of these reads imports or writes a file.
#[test]
#[allow(clippy::too_many_lines)]
fn read_waits_out_an_in_flight_jsonl_publication_instead_of_refusing() {
    let workspace = BrWorkspace::new();
    run_success(
        &workspace,
        &["init", "--prefix", "inflight"],
        "inflight_init",
    );
    let id = create_issue(&workspace, &["create", "Settled title"], "inflight_seed");
    let beads_dir = workspace.root.join(".beads");
    let jsonl_path = beads_dir.join("issues.jsonl");
    let settled = fs::read(&jsonl_path).expect("settled JSONL");
    let published = jsonl_with_title(&settled, &id, "Published before its hash");
    assert_ne!(settled, published);
    // Publish the way writers do: a complete sibling file renamed into place.
    let publish = |bytes: &[u8]| {
        let staged = workspace.root.join("inflight-publication.tmp");
        fs::write(&staged, bytes).expect("stage JSONL");
        fs::rename(&staged, &jsonl_path).expect("publish JSONL");
    };
    let show_title = |run: &BrRun| -> String {
        let shown: Value = serde_json::from_str(&run.stdout).expect("show JSON");
        shown[0]["title"].as_str().expect("title").to_string()
    };

    // 1. The writer settles back to the state the database records: the
    // waiting read serves it, no earlier than the writer let go.
    let writer =
        beads_rust::sync::blocking_jsonl_family_write_lock_with_timeout(&jsonl_path, Some(5_000))
            .expect("hold the JSONL-family authority as a writer");
    publish(&published);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            run_br(
                &workspace,
                ["show", id.as_str(), "--json"],
                "inflight_read_waits",
            )
        });
        std::thread::sleep(Duration::from_millis(1_500));
        assert!(
            !reader.is_finished(),
            "the read finished while the writer still held its JSONL publication: {:?}",
            reader
                .join()
                .map(|run| (run.status, run.stdout, run.stderr))
        );
        publish(&settled);
        let before = regular_file_evidence(&beads_dir);
        drop(writer);
        let run = reader.join().expect("reader thread");
        assert_success(&run, "inflight_read_waits");
        assert!(run.duration >= Duration::from_millis(1_000), "{run:?}");
        assert_eq!(show_title(&run), "Settled title");
        assert_eq!(
            regular_file_evidence(&beads_dir),
            before,
            "the waiting read changed .beads"
        );
    });

    // 2. JSONL is still newer once the writer is gone: the read refuses
    // exactly as it does without a writer.
    let writer =
        beads_rust::sync::blocking_jsonl_family_write_lock_with_timeout(&jsonl_path, Some(5_000))
            .expect("hold the JSONL-family authority again");
    publish(&published);
    let before = regular_file_evidence(&beads_dir);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            run_br(
                &workspace,
                ["show", id.as_str(), "--json"],
                "inflight_read_still_stale",
            )
        });
        std::thread::sleep(Duration::from_millis(500));
        drop(writer);
        let run = reader.join().expect("reader thread");
        assert_eq!(run.status.code(), Some(6), "{run:?}");
        let error: Value = serde_json::from_str(&run.stdout).expect("structured refusal");
        assert_eq!(error["error"]["code"], "SYNC_CONFLICT");
        assert!(
            error["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("br sync --import-only")),
            "{error}"
        );
    });
    assert_eq!(regular_file_evidence(&beads_dir), before);

    // 3. A writer that outlives --lock-timeout is reported as the held lock
    // (retryable), not as JSONL that needs an import.
    publish(&settled);
    let writer =
        beads_rust::sync::blocking_jsonl_family_write_lock_with_timeout(&jsonl_path, Some(5_000))
            .expect("hold the JSONL-family authority a third time");
    publish(&published);
    let before = regular_file_evidence(&beads_dir);
    let run = run_br(
        &workspace,
        ["--lock-timeout", "300", "show", id.as_str(), "--json"],
        "inflight_read_times_out",
    );
    drop(writer);
    assert!(!run.status.success(), "{run:?}");
    let error: Value = serde_json::from_str(&run.stdout).expect("structured timeout");
    assert_eq!(error["error"]["code"], "DATABASE_LOCKED", "{error}");
    assert_eq!(error["error"]["retryable"], true, "{error}");
    assert_eq!(regular_file_evidence(&beads_dir), before);

    publish(&settled);
    let run = run_success(
        &workspace,
        &["show", id.as_str(), "--json"],
        "inflight_read_after_writers",
    );
    assert_eq!(show_title(&run), "Settled title");
}

/// Read every issue with a plain `list --json` and compare the ids. Since
/// GitHub #585 a read refuses while issues.jsonl awaits an import, so this
/// also proves that the earlier writes left no JSONL change pending.
fn assert_lists_exactly(workspace: &BrWorkspace, expected: &[String], label: &str) {
    let run = run_success(workspace, &["list", "--json"], label);
    let list: Value = serde_json::from_str(&extract_json_payload(&run.stdout))
        .unwrap_or_else(|err| panic!("{label}: list JSON: {err}\n{}", run.stdout));
    let mut listed = list["issues"]
        .as_array()
        .unwrap_or_else(|| panic!("{label}: no issues array: {list}"))
        .iter()
        .map(|issue| issue["id"].as_str().expect("issue id").to_owned())
        .collect::<Vec<_>>();
    listed.sort();
    let mut expected = expected.to_vec();
    expected.sort();
    assert_eq!(listed, expected, "{label}");
}

fn create_unexported(workspace: &BrWorkspace, title: &str, label: &str) -> String {
    create_issue(
        workspace,
        &["create", title, "--no-auto-flush", "--no-auto-import"],
        label,
    )
}

fn issues_jsonl(workspace: &BrWorkspace) -> PathBuf {
    workspace.root.join(".beads").join("issues.jsonl")
}

/// The first export after `br init` records the receipt for the empty
/// issues.jsonl init wrote, even when no earlier write imported it. Writes
/// with `--no-auto-import` skip the startup import that normally records it,
/// and the next plain write skips it too because local changes are pending.
/// Its auto-flush then published the JSONL as an unimported source, and every
/// later read refused with "JSONL changes requiring import".
#[test]
fn first_export_after_unimported_writes_records_the_jsonl_receipt() {
    let workspace = BrWorkspace::new();
    run_success(&workspace, &["init"], "first_receipt_init");
    let ids = (0..3)
        .map(|n| {
            create_unexported(
                &workspace,
                &format!("unexported {n}"),
                &format!("first_receipt_create_{n}"),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        fs::read(issues_jsonl(&workspace)).expect("read issues.jsonl"),
        b"",
        "nothing was exported yet"
    );

    run_success(
        &workspace,
        &["update", ids[0].as_str(), "--priority", "1"],
        "first_receipt_update",
    );
    let jsonl = fs::read_to_string(issues_jsonl(&workspace)).expect("read issues.jsonl");
    assert_eq!(jsonl.lines().count(), 3, "{jsonl}");
    assert_lists_exactly(&workspace, &ids, "first_receipt_list");

    // Later plain writes and reads keep working on the recorded receipt.
    let mut ids = ids;
    ids.push(create_issue(
        &workspace,
        &["create", "after the first export"],
        "first_receipt_create_after",
    ));
    assert_lists_exactly(&workspace, &ids, "first_receipt_list_after");
}

/// Control: the creates skip only the flush, so the first one imports the
/// empty init file at startup and records the receipt the usual way.
#[test]
fn first_export_after_unflushed_writes_keeps_the_startup_receipt() {
    let workspace = BrWorkspace::new();
    run_success(&workspace, &["init"], "startup_receipt_init");
    let ids = (0..3)
        .map(|n| {
            create_issue(
                &workspace,
                &["create", &format!("unflushed {n}"), "--no-auto-flush"],
                &format!("startup_receipt_create_{n}"),
            )
        })
        .collect::<Vec<_>>();
    run_success(
        &workspace,
        &["update", ids[0].as_str(), "--priority", "1"],
        "startup_receipt_update",
    );
    assert_lists_exactly(&workspace, &ids, "startup_receipt_list");
}

/// Control: a plain create has already exported once and recorded the
/// receipt; later unimported, unflushed creates then flush incrementally.
#[test]
fn first_export_already_receipted_flushes_later_unimported_writes() {
    let workspace = BrWorkspace::new();
    run_success(&workspace, &["init"], "receipted_init");
    let mut ids = vec![create_issue(
        &workspace,
        &["create", "flushed"],
        "receipted_create_plain",
    )];
    for n in 0..2 {
        ids.push(create_unexported(
            &workspace,
            &format!("unexported {n}"),
            &format!("receipted_create_{n}"),
        ));
    }
    run_success(
        &workspace,
        &["update", ids[0].as_str(), "--priority", "1"],
        "receipted_update",
    );
    assert_lists_exactly(&workspace, &ids, "receipted_list");
}
