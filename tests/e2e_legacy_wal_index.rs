//! GH #521: upgrading br 0.6.0 to 0.7.0 wedged every workspace with
//! "database is busy (recovery in progress)".
//!
//! br 0.6.0's engine kept its WAL index in process memory and never wrote the
//! `-shm` header, so a settled 0.6.0 family is a header-only WAL beside a
//! 32 KiB `-shm` whose header is all zeroes. A newer engine reads that file,
//! finds an index it must rebuild, and a read-only open cannot rebuild it.
//! Running 0.6.0 again after a newer br leaves the same kind of index: one
//! whose salts describe a WAL generation 0.6.0 has since restarted.
//!
//! Ordinary writing commands must rebuild such an index (main and WAL
//! untouched, pre-state retained) and keep working; reads, which are
//! observational since GH #585/#586, must read without writing the live family.

// Automatic index recovery runs only where the engine maps `-shm` and the
// quarantine lock exists (STARTUP_WAL_INDEX_RECOVERY).
#![cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
))]

mod common;

use common::cli::{BrWorkspace, extract_json_payload, run_br, run_br_with_env};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;

const KEPT_TITLE: &str = "created before the upgrade";

fn beads_file(workspace: &BrWorkspace, name: &str) -> PathBuf {
    workspace.root.join(".beads").join(name)
}

fn migration_run_count(workspace: &BrWorkspace) -> usize {
    fs::read_dir(beads_file(workspace, ".br_recovery/schema-migrations"))
        .map_or(0, |entries| entries.filter_map(Result::ok).count())
}

fn settled_workspace() -> BrWorkspace {
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init", "--prefix", "lw"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);
    let create = run_br(&workspace, ["create", KEPT_TITLE], "create_kept");
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let wal = fs::read(beads_file(&workspace, "beads.db-wal")).expect("settled WAL");
    assert_eq!(wal.len(), 32, "fixture precondition: header-only WAL");
    workspace
}

/// The exact `-shm` a settled br 0.6.0 family carries: 32 KiB, a WAL-index
/// header that was never written, read marks 2..4 unused.
fn install_legacy_index(workspace: &BrWorkspace) {
    let mut legacy = vec![0_u8; 32 * 1024];
    legacy[108..120].fill(0xFF);
    fs::write(beads_file(workspace, "beads.db-shm"), legacy).expect("legacy -shm");
}

/// An initialized index whose salts belong to an earlier WAL generation.
fn install_other_generation_index(workspace: &BrWorkspace) {
    let path = beads_file(workspace, "beads.db-shm");
    let mut shm = fs::read(&path).expect("live -shm");
    assert_eq!(shm[12], 1, "fixture precondition: an initialized index");
    shm[32] ^= 0x01;
    shm[80] ^= 0x01;
    fs::write(&path, shm).expect("rewrite -shm");
}

fn listed_titles(workspace: &BrWorkspace, args: &[&str], label: &str) -> Vec<String> {
    let list = run_br(workspace, args.iter().copied(), label);
    assert!(
        list.status.success(),
        "{label}: list must succeed: stdout={} stderr={}",
        list.stdout,
        list.stderr
    );
    let json: Value = serde_json::from_str(&extract_json_payload(&list.stdout)).expect("list JSON");
    json["issues"]
        .as_array()
        .expect("issues array")
        .iter()
        .map(|issue| issue["title"].as_str().expect("title").to_owned())
        .collect()
}

fn assert_recovers(workspace: &BrWorkspace, label: &str) {
    let family = || {
        ["beads.db", "beads.db-wal", "beads.db-shm"]
            .map(|name| fs::read(beads_file(workspace, name)).expect("family member"))
    };
    let before = family();
    let [main_before, wal_before, _] = before.clone();

    // Since GH #585/#586 reads are observational: `ready` reads around the
    // index through a private snapshot, recovers nothing and changes no live
    // byte. The first writing command is the one that rebuilds the index.
    let ready = run_br(workspace, ["ready"], &format!("{label}_ready"));
    assert!(
        ready.status.success(),
        "{label}: ready must succeed after the upgrade: stdout={} stderr={}",
        ready.stdout,
        ready.stderr
    );
    assert!(
        !format!("{}{}", ready.stdout, ready.stderr).contains("recovery in progress"),
        "{label}: {}",
        ready.stderr
    );
    assert!(
        ready.stdout.contains(KEPT_TITLE),
        "{label}: {}",
        ready.stdout
    );
    assert_eq!(
        migration_run_count(workspace),
        0,
        "{label}: reads never recover"
    );
    assert!(
        family() == before,
        "{label}: a read changed the live family"
    );

    let create = run_br(
        workspace,
        ["create", "written after the upgrade"],
        &format!("{label}_create"),
    );
    assert!(
        create.status.success(),
        "{label}: the first write must succeed after the upgrade: stdout={} stderr={}",
        create.stdout,
        create.stderr
    );
    assert!(
        !format!("{}{}", create.stdout, create.stderr).contains("recovery in progress"),
        "{label}: {}",
        create.stderr
    );
    assert_eq!(
        migration_run_count(workspace),
        1,
        "{label}: exactly one retained pre-recovery family"
    );
    let retained = fs::read_dir(beads_file(workspace, ".br_recovery/schema-migrations"))
        .expect("runs")
        .next()
        .expect("one run")
        .expect("run entry")
        .path()
        .join("recovery-before");
    assert_eq!(
        fs::read(retained.join("beads.db")).expect("retained main"),
        main_before,
        "{label}: the pre-state is kept byte-for-byte"
    );
    assert_eq!(
        fs::read(retained.join("beads.db-wal")).expect("retained WAL"),
        wal_before,
        "{label}: the pre-state WAL is kept byte-for-byte"
    );

    // Rebuilt once: later commands neither fail nor copy the family again.
    let create = run_br(
        workspace,
        ["create", "written after the rebuild"],
        &format!("{label}_create_again"),
    );
    assert!(create.status.success(), "{label}: {}", create.stderr);
    let titles = listed_titles(workspace, &["list", "--all", "--json"], label);
    assert!(titles.iter().any(|title| title == KEPT_TITLE), "{titles:?}");
    assert!(
        titles
            .iter()
            .any(|title| title == "written after the upgrade"),
        "{titles:?}"
    );
    assert!(
        titles
            .iter()
            .any(|title| title == "written after the rebuild"),
        "{titles:?}"
    );
    assert_eq!(
        migration_run_count(workspace),
        1,
        "{label}: a rebuilt index must not trigger recovery again"
    );
}

#[test]
fn legacy_index_from_br_060_is_rebuilt_by_ordinary_commands() {
    let workspace = settled_workspace();
    install_legacy_index(&workspace);
    assert_recovers(&workspace, "legacy_060");
}

#[test]
fn index_from_another_wal_generation_is_rebuilt_by_ordinary_commands() {
    let workspace = settled_workspace();
    install_other_generation_index(&workspace);
    assert_recovers(&workspace, "other_generation");
}

#[test]
fn explicit_read_only_reads_the_legacy_family_without_writing_it() {
    let workspace = settled_workspace();
    install_legacy_index(&workspace);
    let family = ["beads.db", "beads.db-wal", "beads.db-shm"]
        .map(|name| fs::read(beads_file(&workspace, name)).expect("family member"));

    let titles = listed_titles(
        &workspace,
        &[
            "--no-auto-import",
            "--no-auto-flush",
            "list",
            "--all",
            "--json",
        ],
        "read_only",
    );
    assert!(titles.iter().any(|title| title == KEPT_TITLE), "{titles:?}");
    assert_eq!(
        ["beads.db", "beads.db-wal", "beads.db-shm"]
            .map(|name| fs::read(beads_file(&workspace, name)).expect("family member")),
        family,
        "an explicit read-only command must not rewrite the live family"
    );
    assert_eq!(migration_run_count(&workspace), 0);
}

/// The exact `-shm` stock SQLite leaves when it is the first connection to a
/// family whose WAL holds no frames, as any SQLite reader of the tracker (bv,
/// the sqlite3 shell) is once br has exited: it rebuilds the index and, with no
/// frame to take a page size from, leaves `szPage`, the frame count and the
/// salts zero under a valid native-order header checksum (#507's shape).
fn install_stock_sqlite_index(workspace: &BrWorkspace) -> Vec<u8> {
    let mut header = [0_u8; 48];
    header[..4].copy_from_slice(&3_007_000_u32.to_ne_bytes());
    header[12] = 1;
    header[13] = u8::from(cfg!(target_endian = "big"));
    let (mut first, mut second) = (0_u32, 0_u32);
    for pair in header[..40].as_chunks::<8>().0 {
        let word = |bytes: &[u8]| u32::from_ne_bytes(bytes.try_into().expect("checksum word"));
        first = first.wrapping_add(word(&pair[..4])).wrapping_add(second);
        second = second.wrapping_add(word(&pair[4..])).wrapping_add(first);
    }
    header[40..44].copy_from_slice(&first.to_ne_bytes());
    header[44..48].copy_from_slice(&second.to_ne_bytes());
    let mut shm = vec![0_u8; 32 * 1024];
    shm[..48].copy_from_slice(&header);
    shm[48..96].copy_from_slice(&header);
    shm[104..120].fill(0xFF); // aReadMark[1..=4] unused
    fs::write(beads_file(workspace, "beads.db-shm"), &shm).expect("stock SQLite -shm");
    shm
}

fn family_bytes(workspace: &BrWorkspace) -> [Vec<u8>; 3] {
    ["beads.db", "beads.db-wal", "beads.db-shm"]
        .map(|name| fs::read(beads_file(workspace, name)).expect("family member"))
}

/// bv reads the tracker with SQLite and then hands agents
/// `br --db <path> --no-auto-import --no-auto-flush show --json -- <id>`.
/// With br 0.7.0 through 0.7.2 every such read-only command failed with
/// "database is busy (recovery in progress)" until some writable command ran.
#[test]
fn read_only_commands_work_after_a_stock_sqlite_reader() {
    let workspace = settled_workspace();
    let listed = run_br(
        &workspace,
        ["--no-auto-import", "--no-auto-flush", "list", "--json"],
        "healthy_list",
    );
    assert!(listed.status.success(), "{}", listed.stderr);
    let json: Value = serde_json::from_str(&extract_json_payload(&listed.stdout)).expect("JSON");
    let id = json["issues"][0]["id"]
        .as_str()
        .expect("issue id")
        .to_owned();
    let installed = install_stock_sqlite_index(&workspace);
    let family = family_bytes(&workspace);
    assert_eq!(family[1].len(), 32, "fixture precondition: header-only WAL");
    assert_eq!(family[2], installed);

    let db = beads_file(&workspace, "beads.db");
    let absolute = db.to_str().expect("utf-8 path");
    let invocations: [&[&str]; 5] = [
        &[
            "--db",
            absolute,
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            "--json",
            "--",
            &id,
        ],
        &[
            "--db",
            ".beads/beads.db",
            "--no-auto-import",
            "--no-auto-flush",
            "show",
            &id,
            "--json",
        ],
        &[
            "--no-auto-import",
            "--no-auto-flush",
            "list",
            "--all",
            "--json",
        ],
        &["--no-auto-import", "--no-auto-flush", "ready", "--json"],
        &["--no-auto-import", "--no-auto-flush", "doctor", "--json"],
    ];
    for (index, args) in invocations.iter().enumerate() {
        let label = format!("stock_sqlite_read_only_{index}");
        // Doctor reports a caller's verbose RUST_LOG as a finding of its own,
        // so only the data commands carry the snapshot probe.
        let run = if index == 4 {
            run_br(&workspace, args.iter().copied(), &label)
        } else {
            run_br_with_env(
                &workspace,
                args.iter().copied(),
                [("RUST_LOG", SNAPSHOT_PROBE_LOG)],
                &label,
            )
        };
        let output = format!("{}{}", run.stdout, run.stderr);
        assert!(run.status.success(), "{label} {args:?}: {output}");
        assert!(
            !output.contains("recovery in progress"),
            "{label}: {output}"
        );
        // FrankenSQLite 0.4.6+ admits stock SQLite's empty index (fsqlite
        // GH#431): the engine reads the live family, with no private copy.
        assert!(
            !output.contains(SNAPSHOT_MARKER),
            "{label}: the engine must read the family directly: {output}"
        );
        assert!(
            output.contains(KEPT_TITLE) || index == 4,
            "{label}: {output}"
        );
        assert_eq!(
            family_bytes(&workspace),
            family,
            "{label}: a read-only command must not rewrite the live family"
        );
    }
    assert_eq!(migration_run_count(&workspace), 0);
    assert_eq!(wal_index_quarantine_count(&workspace), 0);
}

/// `RUST_LOG` that surfaces only the private-snapshot event.
const SNAPSHOT_PROBE_LOG: &str = "error,br::read_snapshot=info";
/// The event a read-only open logs when it copies the family to a snapshot.
const SNAPSHOT_MARKER: &str = "reading a private snapshot";

/// GH #598: the pending-merge advisory and the command must share the
/// admitted snapshot. A WAL-only edit and an unusable derived index force
/// actual private recovery, so counting a startup log alone cannot pass.
#[test]
#[allow(clippy::too_many_lines)]
fn read_startup_reuses_one_private_wal_recovery_for_pending_merge_inspection() {
    use beads_rust::franken_sync::{Connection, SqliteValue};

    for receipt in ["absent", "legacy", "malformed"] {
        for no_auto_sync in [false, true] {
            let workspace = settled_workspace();
            let listed = run_br(&workspace, ["list", "--all", "--json"], "find_issue");
            assert!(listed.status.success(), "{}", listed.stderr);
            let json: Value = serde_json::from_str(&extract_json_payload(&listed.stdout)).unwrap();
            let id = json["issues"][0]["id"].as_str().unwrap();
            let sentinel = format!("WAL-only {receipt} {no_auto_sync}");
            let db = beads_file(&workspace, "beads.db");
            let mut writer = Connection::open(db.to_string_lossy().into_owned()).unwrap();
            writer.execute("PRAGMA wal_autocheckpoint=0").unwrap();
            writer
                .execute_with_params(
                    "UPDATE issues SET title=?1 WHERE id=?2",
                    &[SqliteValue::from(sentinel.as_str()), SqliteValue::from(id)],
                )
                .unwrap();
            if receipt != "absent" {
                let key = if receipt == "legacy" {
                    "sync_merge_pending_v1"
                } else {
                    "sync_merge_pending_v2"
                };
                writer
                    .execute_with_params(
                        "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)",
                        &[
                            SqliteValue::from(key),
                            SqliteValue::from("not-a-valid-receipt"),
                        ],
                    )
                    .unwrap();
            }
            writer.close_without_checkpoint_in_place().unwrap();
            drop(writer);
            install_legacy_index(&workspace);
            if receipt != "absent" {
                // The pending verdict must precede freshness. Without that
                // ordering, this newer source would refuse the read or sync
                // it, rather than preserve the committed WAL-only title.
                let jsonl = beads_file(&workspace, "issues.jsonl");
                let changed = fs::read_to_string(&jsonl)
                    .unwrap()
                    .lines()
                    .map(|line| {
                        let mut issue: Value = serde_json::from_str(line).unwrap();
                        issue["title"] = "New JSONL must not supersede pending merge".into();
                        issue["updated_at"] = "2999-01-01T00:00:00Z".into();
                        serde_json::to_string(&issue).unwrap()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                fs::write(jsonl, format!("{changed}\n")).unwrap();
            }
            let before = family_bytes(&workspace);
            let jsonl_before = fs::read(beads_file(&workspace, "issues.jsonl")).unwrap();
            assert!(before[1].len() > 32, "fixture must contain WAL frames");
            assert!(
                !before[0]
                    .windows(sentinel.len())
                    .any(|bytes| bytes == sentinel.as_bytes()),
                "the main file must not contain the WAL-only title"
            );
            assert!(
                before[1]
                    .windows(sentinel.len())
                    .any(|bytes| bytes == sentinel.as_bytes()),
                "the committed WAL must contain the title"
            );
            let mut args = vec!["show", id, "--json"];
            if no_auto_sync {
                args.extend(["--no-auto-import", "--no-auto-flush"]);
            }
            let run = run_br_with_env(
                &workspace,
                args,
                [("RUST_LOG", SNAPSHOT_PROBE_LOG)],
                &format!("reused_recovery_{receipt}_{no_auto_sync}"),
            );
            assert!(run.status.success(), "{} {}", run.stdout, run.stderr);
            let shown: Value = serde_json::from_str(&run.stdout).expect("complete show JSON");
            assert_eq!(shown[0]["id"], id);
            assert_eq!(shown[0]["title"], sentinel);
            assert_eq!(
                run.stderr.matches(SNAPSHOT_MARKER).count(),
                1,
                "one private WAL recovery must serve both inspection and show: {}",
                run.stderr
            );
            if receipt != "absent" {
                assert!(run.stderr.contains(receipt), "{}", run.stderr);
                assert!(run.stderr.contains("pending"), "{}", run.stderr);
            }
            assert_eq!(family_bytes(&workspace), before, "live family changed");
            assert_eq!(
                fs::read(beads_file(&workspace, "issues.jsonl")).unwrap(),
                jsonl_before,
                "read startup must not synchronize the WAL-only edit"
            );
            assert_eq!(migration_run_count(&workspace), 0);
            assert_eq!(wal_index_quarantine_count(&workspace), 0);
        }
    }
}

fn wal_index_quarantine_count(workspace: &BrWorkspace) -> usize {
    fs::read_dir(workspace.root.join(".beads"))
        .expect(".beads")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".br-wal-index-")
        })
        .count()
}

/// GH#555: an ordinary write binds stock's valid empty index in place. It
/// must not quarantine it or retain a recovery family after every bv read.
#[test]
fn ordinary_command_accepts_a_stock_sqlite_index_without_recovery() {
    let workspace = settled_workspace();
    let installed = install_stock_sqlite_index(&workspace);
    let create = run_br(&workspace, ["create", "after the SQLite reader"], "create");
    assert!(
        create.status.success(),
        "{} {}",
        create.stdout,
        create.stderr
    );
    let rebuilt = fs::read(beads_file(&workspace, "beads.db-shm")).expect("rebuilt -shm");
    assert_ne!(rebuilt[..96], installed[..96], "the live index was rebuilt");

    assert_eq!(migration_run_count(&workspace), 0);
    assert_eq!(wal_index_quarantine_count(&workspace), 0);

    // Another stock SQLite read and write must also avoid recovery.
    let second = install_stock_sqlite_index(&workspace);
    let again = run_br(
        &workspace,
        ["create", "after a second read"],
        "create_again",
    );
    assert!(again.status.success(), "{} {}", again.stdout, again.stderr);
    assert_eq!(migration_run_count(&workspace), 0);
    assert_ne!(
        fs::read(beads_file(&workspace, "beads.db-shm")).expect("rebuilt -shm")[..96],
        second[..96]
    );
    let titles = listed_titles(
        &workspace,
        &[
            "--no-auto-import",
            "--no-auto-flush",
            "list",
            "--all",
            "--json",
        ],
        "after_rebuild",
    );
    assert!(titles.iter().any(|title| title == KEPT_TITLE), "{titles:?}");
    assert!(
        titles
            .iter()
            .any(|title| title == "after the SQLite reader"),
        "{titles:?}"
    );

    assert_eq!(wal_index_quarantine_count(&workspace), 0);
}

/// Run the reporter's CLI sequence with bv's modernc SQLite driver, rather
/// than installing synthetic headers. Keep metadata and certificate sidecars
/// at their real paths and require each read to preserve durable bytes.
#[test]
#[ignore = "requires BR_TEST_BV_BIN pointing to a built bv"]
fn repeated_bv_robot_reads_do_not_trigger_br_recovery_gh555() {
    let bv = std::env::var_os("BR_TEST_BV_BIN").expect("BR_TEST_BV_BIN");
    // bv verifies its claim route by resolving br through PATH. Pin that
    // lookup to this Cargo build, even when no br is installed globally.
    let br = PathBuf::from(env!("CARGO_BIN_EXE_br"));
    let mut search_paths = vec![br.parent().expect("br binary directory").to_path_buf()];
    search_paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let viewer_path = std::env::join_paths(search_paths).expect("viewer PATH");
    let workspace = settled_workspace();
    let db = beads_file(&workspace, "beads.db");
    let protected = || {
        [
            "beads.db",
            "beads.db-wal",
            "beads.db-wal-cert",
            "beads.db-wal-cert-head",
        ]
        .map(|name| match fs::read(beads_file(&workspace, name)) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("read {name}: {error}"),
        })
    };
    for index in 0..12 {
        let before = protected();
        let read = std::process::Command::new(&bv)
            .args(["--db", db.to_str().unwrap(), "--robot-next"])
            .current_dir(&workspace.root)
            .env("BEADS_DIR", workspace.root.join(".beads"))
            .env("PATH", &viewer_path)
            .output()
            .expect("run bv");
        assert!(
            read.status.success(),
            "bv: {}",
            String::from_utf8_lossy(&read.stderr)
        );
        let next: Value = serde_json::from_slice(&read.stdout).expect("bv robot JSON");
        assert!(
            next["id"].is_string(),
            "bv must select a live issue: {next}"
        );
        assert_eq!(protected(), before, "bv must not change durable payloads");
        let titles = listed_titles(
            &workspace,
            &["list", "--all", "--json"],
            &format!("bv_list_{index}"),
        );
        assert_eq!(
            titles.len(),
            index + 1,
            "every previous write remains visible"
        );
        let title = format!("after bv read {index}");
        let create = run_br(
            &workspace,
            ["create", &title],
            &format!("bv_create_{index}"),
        );
        assert!(
            create.status.success(),
            "{} {}",
            create.stdout,
            create.stderr
        );
        assert_eq!(migration_run_count(&workspace), 0);
        assert_eq!(wal_index_quarantine_count(&workspace), 0);
    }
    assert_eq!(
        listed_titles(&workspace, &["list", "--all", "--json"], "bv_final").len(),
        13
    );
}

/// Index damage outside the shapes read-only commands read around (#507,
/// #521) still refuses reads with "database is busy (recovery in progress)",
/// and ordinary commands refuse on the same engine error. The error has to
/// name the command that rebuilds the index, and that command has to work.
#[test]
fn unrecognized_index_damage_names_and_accepts_explicit_recovery() {
    let workspace = settled_workspace();
    let shm_path = beads_file(&workspace, "beads.db-shm");
    let mut shm = fs::read(&shm_path).expect("live -shm");
    // Tear the index header: its two copies no longer agree.
    shm[16] ^= 0xFF;
    fs::write(&shm_path, &shm).expect("torn -shm");

    let read_only = run_br(
        &workspace,
        ["--no-auto-import", "--no-auto-flush", "list", "--json"],
        "torn_read_only",
    );
    assert!(!read_only.status.success(), "{}", read_only.stdout);
    let output = format!("{}{}", read_only.stdout, read_only.stderr);
    assert!(output.contains("recovery in progress"), "{output}");
    // Structured output: a warning object may precede the error object.
    let hint = [&read_only.stdout, &read_only.stderr]
        .into_iter()
        .flat_map(|stream| {
            serde_json::Deserializer::from_str(stream)
                .into_iter::<Value>()
                .map_while(Result::ok)
                .collect::<Vec<_>>()
        })
        .find_map(|value| value["error"]["hint"].as_str().map(str::to_owned))
        .unwrap_or_else(|| panic!("the error JSON carries a hint: {output}"));
    assert!(hint.contains("br doctor migrate-schema recover"), "{hint}");

    let create = run_br(
        &workspace,
        ["create", "blocked by the index"],
        "torn_create",
    );
    assert!(!create.status.success());
    let output = format!("{}{}", create.stdout, create.stderr);
    assert!(
        output.contains("br doctor migrate-schema recover"),
        "{output}"
    );

    let recover = run_br(
        &workspace,
        ["doctor", "migrate-schema", "recover", "--json"],
        "torn_recover",
    );
    assert!(
        recover.status.success(),
        "{} {}",
        recover.stdout,
        recover.stderr
    );
    let titles = listed_titles(
        &workspace,
        &[
            "--no-auto-import",
            "--no-auto-flush",
            "list",
            "--all",
            "--json",
        ],
        "torn_after_recover",
    );
    assert!(titles.iter().any(|title| title == KEPT_TITLE), "{titles:?}");
}
