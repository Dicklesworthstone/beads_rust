mod common;

use common::cli::{BrRun, BrWorkspace, extract_json_payload, run_br};
use common::{
    WorkspaceFailureCommandOutcome, WorkspaceFailureFixtureMetadata,
    isolated_workspace_failure_fixture, list_workspace_failure_fixtures,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

struct FixtureWorkspace {
    metadata: WorkspaceFailureFixtureMetadata,
    beads_dir: PathBuf,
    workspace: BrWorkspace,
    preservation_evidence: Option<PreservationRefusalEvidence>,
}

struct PreservationRefusalEvidence {
    source_bytes: BTreeMap<PathBuf, Vec<u8>>,
    family_paths: Vec<PathBuf>,
    recovery_bytes: BTreeMap<PathBuf, Vec<u8>>,
    #[cfg(unix)]
    database_metadata: fs::Metadata,
}

impl PreservationRefusalEvidence {
    fn capture(fixture: &FixtureWorkspace) -> Self {
        let mut source_bytes = BTreeMap::new();
        let mut family_paths = Vec::new();
        for entry in fs::read_dir(&fixture.beads_dir).expect("read refusal fixture") {
            let entry = entry.expect("refusal fixture entry");
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("beads.db") {
                let path = entry.path();
                family_paths.push(path.clone());
                // Opening the engine may change derived SHM lock state.
                // Committed source bytes and historical primary backups
                // must remain unchanged when replacement is refused.
                if matches!(
                    name.as_ref(),
                    "beads.db" | "beads.db-wal" | "beads.db-journal"
                ) || name.starts_with("beads.db.")
                {
                    source_bytes.insert(path.clone(), fs::read(path).expect("read source bytes"));
                }
            } else if name.starts_with(".fixture_") {
                for (relative, bytes) in retained_tree_bytes(&entry.path()) {
                    source_bytes.insert(entry.path().join(relative), bytes);
                }
            }
        }
        let jsonl_path = fixture.beads_dir.join("issues.jsonl");
        source_bytes.insert(
            jsonl_path.clone(),
            fs::read(jsonl_path).expect("read fixture JSONL"),
        );
        Self {
            source_bytes,
            family_paths,
            recovery_bytes: retained_tree_bytes(&fixture.beads_dir.join(".br_recovery")),
            #[cfg(unix)]
            database_metadata: fs::metadata(current_database_path(fixture))
                .expect("original fixture database metadata"),
        }
    }

    fn assert_unchanged(&self, fixture: &FixtureWorkspace) {
        for name in ["beads.db", "beads.db-wal", "beads.db-journal"] {
            let path = fixture.beads_dir.join(name);
            let observed = match fs::read(&path) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("read current source {}: {error}", path.display()),
            };
            assert_eq!(
                observed.as_ref(),
                self.source_bytes.get(&path),
                "refusal changed the data-bearing family inventory: {}",
                path.display()
            );
        }
        for path in &self.family_paths {
            assert!(
                path.is_file(),
                "original family member was moved or removed: {}",
                path.display()
            );
        }
        for (path, bytes) in &self.source_bytes {
            assert_eq!(
                fs::read(path).expect("read retained source"),
                *bytes,
                "refusal changed source bytes: {}",
                path.display()
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let after = fs::metadata(current_database_path(fixture))
                .expect("retained fixture database metadata");
            assert_eq!(
                (after.dev(), after.ino()),
                (self.database_metadata.dev(), self.database_metadata.ino()),
                "refusal must not install a replacement database"
            );
        }
        assert_eq!(
            retained_tree_bytes(&fixture.beads_dir.join(".br_recovery")),
            self.recovery_bytes,
            "refusal must keep prior recovery evidence without creating a rebuild backup"
        );
    }
}

fn retained_tree_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn collect(root: &Path, path: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(path).expect("read retained fixture directory") {
            let entry = entry.expect("retained fixture entry");
            let kind = entry.file_type().expect("retained fixture entry type");
            if kind.is_dir() {
                collect(root, &entry.path(), files);
            } else {
                assert!(
                    kind.is_file(),
                    "fixture evidence must be a regular file: {}",
                    entry.path().display()
                );
                files.insert(
                    entry
                        .path()
                        .strip_prefix(root)
                        .expect("fixture relative path")
                        .to_path_buf(),
                    fs::read(entry.path()).expect("read retained fixture file"),
                );
            }
        }
    }
    let mut files = BTreeMap::new();
    match fs::symlink_metadata(root) {
        Ok(metadata) => {
            assert!(
                metadata.is_dir(),
                "retained fixture root must be a directory: {}",
                root.display()
            );
            collect(root, root, &mut files);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("inspect retained fixture root {}: {error}", root.display()),
    }
    files
}

fn fixture_workspace(name: &str) -> FixtureWorkspace {
    let isolated = isolated_workspace_failure_fixture(name).expect("isolated fixture");
    let metadata = isolated.fixture.metadata.clone();
    let root = isolated.root.clone();
    let beads_dir = isolated.beads_dir.clone();
    let log_dir = root.join("logs");
    fs::create_dir_all(&log_dir).expect("log dir");

    let mut fixture = FixtureWorkspace {
        metadata,
        beads_dir,
        workspace: BrWorkspace {
            temp_dir: isolated.temp_dir,
            root,
            log_dir,
        },
        preservation_evidence: None,
    };

    match name {
        "corrupt_db_text" => prepare_current_corrupt_db_text(&fixture),
        "db_jsonl_disagreement" => prepare_current_db_jsonl_disagreement(&fixture),
        "duplicate_config_rows" => prepare_current_duplicate_config_rows(&fixture),
        "interrupted_rebuild_leftovers" => {
            prepare_current_interrupted_rebuild_leftovers(&fixture);
        }
        "journal_sidecar_leftover" => prepare_current_journal_sidecar_leftover(&fixture),
        "jsonl_conflict_markers" => prepare_current_jsonl_conflict_markers(&fixture),
        "metadata_custom_paths" => prepare_current_metadata_custom_paths(&fixture),
        "orphan_shm_sidecar" => prepare_current_orphan_shm_sidecar(&fixture),
        "orphaned_lock_file" => {
            prepare_current_database(&fixture, "orphaned_lock_current_schema_import");
            mark_database_needs_flush(&current_database_path(&fixture));
        }
        "sidecar_wal_without_shm" => prepare_current_wal_without_shm(&fixture),
        _ => {}
    }

    if fixture.metadata.outcome_for("startup/open")
        == Some(WorkspaceFailureCommandOutcome::FailsUnflushedPreservation)
    {
        fixture.preservation_evidence = Some(PreservationRefusalEvidence::capture(&fixture));
    }

    fixture
}

fn prepare_current_corrupt_db_text(fixture: &FixtureWorkspace) {
    preserve_unowned_malformed_primary_wal(fixture);
}

fn prepare_current_interrupted_rebuild_leftovers(fixture: &FixtureWorkspace) {
    let db_path = current_database_path(fixture);
    let backup_path = fixture.beads_dir.join("beads.db.bad_20260312T000000Z");
    let marker_path = fixture
        .beads_dir
        .join(".br_recovery")
        .join("beads.db.20260312T000000Z.rebuild-failed");
    let db_bytes = fs::read(&db_path).expect("read interrupted-rebuild live database");
    let backup_bytes = fs::read(&backup_path).expect("read interrupted-rebuild backup");
    let marker_bytes = fs::read(&marker_path).expect("read interrupted-rebuild marker");

    preserve_unowned_malformed_primary_wal(fixture);

    assert_eq!(
        fs::read(db_path).expect("reread interrupted-rebuild live database"),
        db_bytes,
        "WAL normalization must not change the malformed live database"
    );
    assert_eq!(
        fs::read(backup_path).expect("reread interrupted-rebuild backup"),
        backup_bytes,
        "WAL normalization must not change the preserved backup"
    );
    assert_eq!(
        fs::read(marker_path).expect("reread interrupted-rebuild marker"),
        marker_bytes,
        "WAL normalization must not change the rebuild-failure marker"
    );
}

fn preserve_unowned_malformed_primary_wal(fixture: &FixtureWorkspace) {
    let db_path = current_database_path(fixture);
    let db_bytes = fs::read(&db_path).expect("read malformed-primary fixture database");
    assert!(
        !db_bytes.starts_with(b"SQLite format 3\0"),
        "malformed-primary fixture should retain a non-SQLite live database"
    );

    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let wal_bytes = fs::read(&wal_path)
        .expect("malformed-primary fixture should retain its historical WAL artifact");
    assert!(
        !wal_bytes.is_empty(),
        "malformed-primary fixture WAL artifact must be nonempty"
    );

    // These fixtures intentionally present a plain-text primary database with
    // valid JSONL available for recovery. Their historical captures also
    // retained a committed legacy-schema WAL, which creates a different,
    // deliberately fail-closed boundary: br must not discard committed frames
    // when the main header cannot establish their authority. Keep that source
    // artifact byte-for-byte in each isolated replay, but move it out of the
    // active database family so the cases exercise the malformed-primary and
    // recovery-debris contracts described by their fixture manifests.
    preserve_generated_artifact(fixture, &wal_path);

    let archived_wal = fixture
        .beads_dir
        .join(".fixture_current_import_artifacts")
        .join("beads.db-wal");
    assert!(!wal_path.exists(), "fixture WAL should not remain active");
    assert_eq!(
        fs::read(archived_wal).expect("read preserved malformed-primary fixture WAL"),
        wal_bytes,
        "preserved fixture WAL should retain its exact bytes"
    );
    assert_eq!(
        fs::read(db_path).expect("reread malformed-primary fixture database"),
        db_bytes,
        "preserving the unrelated WAL must not change the malformed primary"
    );
}

fn prepare_current_db_jsonl_disagreement(fixture: &FixtureWorkspace) {
    let jsonl_path = fixture.beads_dir.join("issues.jsonl");
    let full_jsonl = fs::read_to_string(&jsonl_path).expect("read drift fixture JSONL");
    let seed_record = full_jsonl
        .lines()
        .find(|line| !line.trim().is_empty())
        .expect("drift fixture should contain a seed record");

    // The checked-in fixture predates the reviewed migration floor (schema
    // 4), so current startup correctly refuses to mutate it. Preserve that
    // historical family in the ephemeral copy, build a current database from
    // the seed record through the public import surface, then restore the full
    // two-record JSONL. The resulting current-schema workspace still carries
    // the exact DB/JSONL disagreement this fixture exists to exercise.
    preserve_legacy_database_family(fixture, &current_database_path(fixture));

    let full_backup = fixture.beads_dir.join("issues.fixture-full.jsonl");
    fs::rename(&jsonl_path, &full_backup).expect("preserve full fixture JSONL");
    fs::write(&jsonl_path, format!("{seed_record}\n")).expect("write seed-only fixture JSONL");

    import_current_database(fixture, "db_jsonl_disagreement_current_schema_import");

    let seed_backup = fixture.beads_dir.join("issues.fixture-seed.jsonl");
    fs::rename(&jsonl_path, seed_backup).expect("preserve seed-only fixture JSONL");
    fs::rename(full_backup, &jsonl_path).expect("restore full drift fixture JSONL");
    // `sync --status` distinguishes this one-sided disagreement using the
    // export timestamp as well as the content witness. Rewrite the exact
    // preserved bytes after the current database is created so the fixture
    // truthfully presents JSONL as the newer side.
    fs::write(jsonl_path, full_jsonl).expect("refresh full drift fixture timestamp");
}

fn prepare_current_duplicate_config_rows(fixture: &FixtureWorkspace) {
    // The checked-in database is intentionally historical (schema 4), but
    // the recovery surface under test is duplicate config rows, not an
    // unsupported schema jump. Rebuild from the fixture's public JSONL, then
    // inject exactly that higher-level invariant violation into schema 17.
    preserve_legacy_database_family(fixture, &current_database_path(fixture));
    import_current_database(fixture, "duplicate_config_rows_current_schema_import");

    let db_path = fixture.beads_dir.join("beads.db");
    let connection = beads_rust::franken_sync::Connection::open(db_path.display().to_string())
        .expect("open current duplicate-config fixture database");
    connection
        .execute("DELETE FROM config WHERE key = 'issue_prefix'")
        .expect("clear imported issue prefix");
    connection
        .execute("INSERT INTO config (key, value) VALUES ('issue_prefix', 'fixture-alt')")
        .expect("insert first duplicate config row");
    connection
        .execute("INSERT INTO config (key, value) VALUES ('issue_prefix', 'workspace')")
        .expect("insert second duplicate config row");
    connection
        .close()
        .expect("close duplicate-config fixture database");
}

fn prepare_current_journal_sidecar_leftover(fixture: &FixtureWorkspace) {
    let db_path = current_database_path(fixture);
    let journal_path = PathBuf::from(format!("{}-journal", db_path.display()));
    let mut journal = fs::read(&journal_path).expect("read historical rollback journal fixture");
    assert!(
        !journal.is_empty(),
        "rollback journal fixture must not be empty"
    );

    prepare_current_database(fixture, "journal_sidecar_current_schema_import");
    mark_database_needs_flush(&db_path);
    preserve_generated_artifact(fixture, &journal_path);

    // SQLite's PERSIST commit marker is the first journal byte. A zero byte
    // makes the retained journal definitively non-hot, so FrankenSQLite can
    // open the healthy database without mistaking arbitrary garbage for a
    // crash-recovery authority. Doctor still sees the retained sidecar and
    // reports the external-interference anomaly this fixture owns.
    journal[0] = 0;
    fs::write(journal_path, journal).expect("write non-hot rollback journal fixture");
}

fn prepare_current_jsonl_conflict_markers(fixture: &FixtureWorkspace) {
    let jsonl_path = fixture.beads_dir.join("issues.jsonl");
    let conflict_jsonl = fs::read_to_string(&jsonl_path).expect("read conflict fixture JSONL");
    let seed_record = conflict_jsonl
        .lines()
        .find(|line| line.trim_start().starts_with('{'))
        .expect("conflict fixture should retain a valid seed record");

    preserve_legacy_database_family(fixture, &current_database_path(fixture));
    let conflict_backup = fixture.beads_dir.join("issues.fixture-conflict.jsonl");
    fs::rename(&jsonl_path, &conflict_backup).expect("preserve conflict fixture JSONL");
    fs::write(&jsonl_path, format!("{seed_record}\n")).expect("write conflict seed JSONL");
    import_current_database(fixture, "jsonl_conflict_current_schema_import");
    mark_database_needs_flush(&current_database_path(fixture));

    let seed_backup = fixture.beads_dir.join("issues.fixture-seed.jsonl");
    fs::rename(&jsonl_path, seed_backup).expect("preserve conflict seed JSONL");
    fs::rename(conflict_backup, &jsonl_path).expect("restore conflict fixture JSONL");
    fs::write(jsonl_path, conflict_jsonl).expect("refresh conflict fixture timestamp");
}

fn prepare_current_metadata_custom_paths(fixture: &FixtureWorkspace) {
    let db_path = current_database_path(fixture);
    prepare_current_database(fixture, "metadata_custom_paths_current_schema_import");
    mark_database_needs_flush(&db_path);
}

fn prepare_current_orphan_shm_sidecar(fixture: &FixtureWorkspace) {
    let db_path = current_database_path(fixture);
    let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));
    let shm = fs::read(&shm_path).expect("read historical orphan SHM fixture");

    prepare_current_database(fixture, "orphan_shm_current_schema_import");
    mark_database_needs_flush(&db_path);
    preserve_generated_artifact(
        fixture,
        &PathBuf::from(format!("{}-wal", db_path.display())),
    );
    preserve_generated_artifact(fixture, &shm_path);
    fs::write(shm_path, shm).expect("restore orphan SHM fixture");
}

#[allow(clippy::too_many_lines)]
fn prepare_current_wal_without_shm(fixture: &FixtureWorkspace) {
    let db_path = current_database_path(fixture);
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));
    let historical_wal = fs::read(&wal_path).expect("read historical WAL-only fixture");
    let import_recovery = fixture.beads_dir.join(".br_recovery");
    match fs::symlink_metadata(&import_recovery) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => panic!("checked-in WAL-only fixture must not own recovery artifacts"),
        Err(error) => panic!("inspect checked-in WAL-only recovery path: {error}"),
    }

    prepare_current_database(fixture, "wal_without_shm_current_schema_import");
    let archived_historical_wal = fixture
        .beads_dir
        .join(".fixture_legacy_database_family")
        .join("beads.db-wal");
    assert_eq!(
        fs::read(archived_historical_wal).expect("read preserved historical WAL placeholder"),
        historical_wal,
        "current-schema preparation must preserve the historical WAL placeholder"
    );

    // The checked-in sidecar is a textual historical placeholder, not a WAL
    // that belongs to the checked-in database. Restoring it beside the newly
    // imported current-schema database would manufacture an invalid mixed
    // family that writable startup must reject. Keep the import-generated WAL
    // that actually belongs to the current database, preserving any generated
    // SHM outside the active family so this replay exercises the documented
    // healthy WAL-without-SHM topology.
    let current_wal = fs::read(&wal_path).expect("read current import-generated WAL");
    assert!(
        current_wal.len() >= 32,
        "current import-generated WAL must include a complete header"
    );
    let wal_magic = u32::from_be_bytes(
        current_wal[..4]
            .try_into()
            .expect("WAL header prefix should contain four bytes"),
    );
    assert!(
        matches!(wal_magic, 0x377f_0682 | 0x377f_0683),
        "current import-generated WAL must have a canonical SQLite WAL magic"
    );
    assert_ne!(
        current_wal, historical_wal,
        "active WAL must not reuse the unrelated historical placeholder"
    );

    // FrankenSQLite may leave either no SHM or a zero-length placeholder after
    // this import. Preserve the exact artifact when it exists; its size does
    // not make it part of the active WAL-only topology exercised below.
    let current_shm = match fs::read(&shm_path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("read current import-generated SHM: {error}"),
    };
    preserve_generated_artifact(fixture, &shm_path);
    let archived_shm = fixture
        .beads_dir
        .join(".fixture_current_import_artifacts")
        .join("beads.db-shm");
    assert!(!shm_path.exists(), "fixture SHM should not remain active");
    if let Some(current_shm) = current_shm {
        assert_eq!(
            fs::read(archived_shm).expect("read preserved current import-generated SHM"),
            current_shm,
            "preserved SHM should retain its exact bytes"
        );
    } else {
        assert!(
            !archived_shm.exists(),
            "fixture should not manufacture an archived SHM"
        );
    }

    // Import compaction retains the database generation it replaced under
    // `.br_recovery`. Those forensic backups describe fixture construction,
    // not the healthy WAL-only topology under test. Preserve the whole tree
    // outside doctor's active recovery path, including an empty directory.
    let import_recovery_entries = match fs::symlink_metadata(&import_recovery) {
        Ok(metadata) => {
            assert!(
                metadata.is_dir(),
                "current import recovery artifact must be a directory"
            );
            Some(sorted_directory_entry_names(
                &import_recovery,
                "read current import recovery artifacts",
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("inspect current import recovery artifacts: {error}"),
    };
    preserve_generated_artifact(fixture, &import_recovery);
    let archived_recovery = fixture
        .beads_dir
        .join(".fixture_current_import_artifacts")
        .join(".br_recovery");
    match fs::symlink_metadata(&import_recovery) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => panic!("fixture import recovery artifacts should not remain active"),
        Err(error) => panic!("verify archived import recovery path: {error}"),
    }
    if let Some(import_recovery_entries) = import_recovery_entries {
        assert_eq!(
            sorted_directory_entry_names(
                &archived_recovery,
                "read preserved current import recovery artifacts",
            ),
            import_recovery_entries,
            "preserved import recovery tree should retain its exact top-level inventory"
        );
    } else {
        assert!(
            !archived_recovery.exists(),
            "fixture should not manufacture an archived recovery directory"
        );
    }
    assert_eq!(
        fs::read(wal_path).expect("reread current WAL-without-SHM fixture"),
        current_wal,
        "removing SHM must not change the current database's WAL"
    );
}

fn prepare_current_database(fixture: &FixtureWorkspace, label: &str) {
    let db_path = current_database_path(fixture);
    preserve_legacy_database_family(fixture, &db_path);
    import_current_database(fixture, label);
}

fn current_database_path(fixture: &FixtureWorkspace) -> PathBuf {
    if fixture.metadata.name == "metadata_custom_paths" {
        fixture.beads_dir.join("custom.db")
    } else {
        fixture.beads_dir.join("beads.db")
    }
}

fn preserve_legacy_database_family(fixture: &FixtureWorkspace, db_path: &Path) {
    let legacy_dir = fixture.beads_dir.join(".fixture_legacy_database_family");
    fs::create_dir_all(&legacy_dir).expect("create legacy fixture directory");
    let db_name = db_path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("fixture database path should have a UTF-8 file name");
    let sidecar_prefix = format!("{db_name}-");
    let mut database_family = fs::read_dir(&fixture.beads_dir)
        .expect("read fixture directory")
        .filter_map(std::result::Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name == db_name || name.starts_with(&sidecar_prefix))
        })
        .collect::<Vec<_>>();
    database_family.sort_by_key(std::fs::DirEntry::file_name);
    for entry in database_family {
        fs::rename(entry.path(), legacy_dir.join(entry.file_name()))
            .expect("preserve legacy database family");
    }
}

fn preserve_generated_artifact(fixture: &FixtureWorkspace, path: &Path) {
    if fs::symlink_metadata(path).is_err() {
        return;
    }
    let archive = fixture.beads_dir.join(".fixture_current_import_artifacts");
    fs::create_dir_all(&archive).expect("create current-import artifact archive");
    let file_name = path
        .file_name()
        .expect("generated fixture artifact should have a file name");
    fs::rename(path, archive.join(file_name)).expect("preserve current-import artifact");
}

fn sorted_directory_entry_names(path: &Path, context: &str) -> Vec<std::ffi::OsString> {
    let mut names = fs::read_dir(path)
        .unwrap_or_else(|error| panic!("{context}: {error}"))
        .map(|entry| {
            entry
                .unwrap_or_else(|error| panic!("{context}: {error}"))
                .file_name()
        })
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn mark_database_needs_flush(db_path: &Path) {
    let connection = beads_rust::franken_sync::Connection::open(db_path.display().to_string())
        .expect("open current fixture database for DB-newer witness");
    connection
        .execute("DELETE FROM metadata WHERE key = 'needs_flush'")
        .expect("clear imported needs_flush witness");
    connection
        .execute("INSERT INTO metadata (key, value) VALUES ('needs_flush', 'true')")
        .expect("mark current fixture database newer than JSONL");
    connection.close().expect("close DB-newer fixture database");
}

fn import_current_database(fixture: &FixtureWorkspace, label: &str) {
    let import = run_br(
        &fixture.workspace,
        ["sync", "--import-only", "--json"],
        label,
    );
    assert!(
        import.status.success(),
        "current-schema fixture import failed: stdout={} stderr={}",
        import.stdout,
        import.stderr
    );
}

fn parse_stdout_json(run: &BrRun, context: &str) -> Value {
    let payload = extract_json_payload(&run.stdout);
    match serde_json::from_str(&payload) {
        Ok(value) => value,
        Err(err) => {
            assert!(
                payload.len() == usize::MAX,
                "{context} should emit valid JSON on stdout: {err}\nstdout={}\nstderr={}",
                run.stdout,
                run.stderr
            );
            Value::Null
        }
    }
}

fn doctor_check<'a>(doctor_json: &'a Value, name: &str) -> &'a Value {
    let Some(check) = doctor_json["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|check| check["name"] == name))
    else {
        assert!(
            name.len() == usize::MAX,
            "doctor report missing check '{name}': {doctor_json}"
        );
        return doctor_json;
    };
    check
}

fn surface_label(name: &str, surface: &str) -> String {
    let slug: String = surface
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect();
    format!("{name}_{slug}")
}

fn run_surface(fixture: &FixtureWorkspace, surface: &str) -> BrRun {
    let label = surface_label(&fixture.metadata.name, surface);
    match surface {
        // The malformed-primary manifests describe refusal at ordinary
        // writable startup. Reads have a separate observational contract;
        // disable sync here so this probe reaches the opener itself.
        "startup/open" | "create" if fixture.preservation_evidence.is_some() => run_br(
            &fixture.workspace,
            [
                "create",
                "Replay preservation refusal probe",
                "--no-auto-import",
                "--no-auto-flush",
                "--json",
            ],
            &label,
        ),
        "startup/open" => run_br(&fixture.workspace, ["list", "--json"], &label),
        "create" => run_br(
            &fixture.workspace,
            ["create", "Replay harness probe", "--json"],
            &label,
        ),
        "doctor" => run_br(&fixture.workspace, ["doctor", "--json"], &label),
        "doctor --repair" => run_br(&fixture.workspace, ["doctor", "--repair", "--json"], &label),
        "sync --status" => run_br(&fixture.workspace, ["sync", "--status", "--json"], &label),
        "sync --import-only" => run_br(
            &fixture.workspace,
            ["sync", "--import-only", "--json"],
            &label,
        ),
        "list --no-db" => run_br(&fixture.workspace, ["--no-db", "list", "--json"], &label),
        "config get" => run_br(
            &fixture.workspace,
            ["config", "get", "issue_prefix", "--json"],
            &label,
        ),
        "config list" => run_br(&fixture.workspace, ["config", "list", "--json"], &label),
        "history" => run_br(&fixture.workspace, ["history", "list", "--json"], &label),
        "where" => run_br(&fixture.workspace, ["where", "--json"], &label),
        "info" => run_br(&fixture.workspace, ["info", "--json"], &label),
        other => unreachable!("unsupported replay surface '{other}'"),
    }
}

fn assert_sqlite_header(db_path: &Path, context: &str) {
    let bytes = match fs::read(db_path) {
        Ok(bytes) => bytes,
        Err(err) => {
            assert!(
                context.len() == usize::MAX,
                "{context} should leave a readable SQLite database at {}: {err}",
                db_path.display()
            );
            Vec::new()
        }
    };
    assert!(
        bytes.starts_with(b"SQLite format 3\0"),
        "{context} should leave a SQLite database header at {}",
        db_path.display()
    );
}

fn resolved_database_path(fixture: &FixtureWorkspace, surface: &str) -> PathBuf {
    let where_run = run_br(
        &fixture.workspace,
        ["where", "--json"],
        &surface_label(&fixture.metadata.name, surface),
    );
    assert!(
        where_run.status.success(),
        "{} {surface} failed: {}",
        fixture.metadata.name,
        where_run.stderr
    );
    let where_json = parse_stdout_json(&where_run, &format!("{} {surface}", fixture.metadata.name));
    where_json["database_path"]
        .as_str()
        .map(PathBuf::from)
        .expect("where output should include database_path")
}

fn assert_config_error(run: &BrRun, needle: &str, context: &str) {
    assert!(
        !run.status.success(),
        "{context} should fail\nstdout={}\nstderr={}",
        run.stdout,
        run.stderr
    );
    let error_json = parse_stdout_json(run, context);
    assert_eq!(
        error_json["error"]["code"].as_str(),
        Some("CONFIG_ERROR"),
        "{context} should surface CONFIG_ERROR: {error_json}"
    );
    assert!(
        error_json["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains(needle)),
        "{context} should mention '{needle}': {error_json}"
    );
}

fn assert_unflushed_preservation_refusal(fixture: &FixtureWorkspace, run: &BrRun, context: &str) {
    assert_eq!(
        run.status.code(),
        Some(6),
        "{context}: expected preservation refusal: {run:?}"
    );
    // Parse the entire stdout so an unnoticed warning or success preamble
    // cannot pass as a valid structured error document.
    let error_json: Value = serde_json::from_str(&run.stdout).unwrap_or_else(|error| {
        panic!("{context}: stdout must be one JSON error: {error}; {run:?}")
    });
    assert_eq!(
        error_json["error"]["code"], "SYNC_CONFLICT",
        "{context}: {error_json}"
    );
    let message = error_json["error"]["message"]
        .as_str()
        .expect("preservation error message");
    for detail in [
        "Automatic database recovery refused",
        "unflushed-state preservation",
        "the original database could not be opened",
        "not replaced",
        ".br_recovery",
        "br doctor --json",
    ] {
        assert!(
            message.contains(detail),
            "{context}: missing {detail:?} in {message}"
        );
    }
    assert!(
        message.contains(&current_database_path(fixture).display().to_string()),
        "{context}: refusal must identify the retained primary: {message}"
    );
    fixture
        .preservation_evidence
        .as_ref()
        .expect("preservation refusal fixture evidence")
        .assert_unchanged(fixture);
}

fn assert_read_only_source_unchanged(
    fixture: &FixtureWorkspace,
    before: &BTreeMap<PathBuf, Vec<u8>>,
) {
    assert_eq!(
        retained_tree_bytes(&fixture.beads_dir),
        *before,
        "observation changed tracker files or created source sidecars"
    );
    fixture
        .preservation_evidence
        .as_ref()
        .expect("malformed-primary preservation evidence")
        .assert_unchanged(fixture);
}

fn expects_observational_read_import_refusal(fixture: &FixtureWorkspace) -> bool {
    matches!(
        fixture.metadata.outcome_for("sync --status"),
        Some(
            WorkspaceFailureCommandOutcome::StatusJsonlNewer
                | WorkspaceFailureCommandOutcome::StatusDiverged
        )
    )
}

fn assert_read_only_import_refusal(
    fixture: &FixtureWorkspace,
    command: &[&str],
    label: &str,
) -> Value {
    let before = retained_tree_bytes(&fixture.beads_dir);
    let mut default_args = command.to_vec();
    default_args.push("--json");
    let refused = run_br(
        &fixture.workspace,
        default_args,
        &format!("{label}_default_refusal"),
    );
    assert_eq!(
        refused.status.code(),
        Some(6),
        "{label}: expected observational read refusal for changed JSONL: {refused:?}"
    );
    let error: Value = serde_json::from_str(&refused.stdout)
        .unwrap_or_else(|err| panic!("{label}: expected one JSON error: {err}; {refused:?}"));
    assert_eq!(error["error"]["code"], "SYNC_CONFLICT", "{label}: {error}");
    let message = error["error"]["message"]
        .as_str()
        .expect("observational read refusal message");
    for detail in [
        "Read-only command found JSONL changes requiring import",
        "br sync --import-only",
        "--allow-stale",
        "--no-auto-import",
    ] {
        assert!(
            message.contains(detail),
            "{label}: missing {detail:?} in observational read refusal: {message}"
        );
    }
    assert!(
        message.contains(&fixture.beads_dir.display().to_string()),
        "{label}: refusal must identify the beads workspace: {message}"
    );
    assert_eq!(
        retained_tree_bytes(&fixture.beads_dir),
        before,
        "{label}: observational read refusal must not mutate tracker files"
    );

    let mut stale_args = command.to_vec();
    stale_args.extend(["--allow-stale", "--json"]);
    let stale_run = run_br(
        &fixture.workspace,
        stale_args,
        &format!("{label}_allow_stale"),
    );
    assert!(
        stale_run.status.success(),
        "{label} with --allow-stale failed: stdout={} stderr={}",
        stale_run.stdout,
        stale_run.stderr
    );
    assert_eq!(
        retained_tree_bytes(&fixture.beads_dir),
        before,
        "{label} with --allow-stale must remain observational"
    );
    parse_stdout_json(&stale_run, &format!("{label} --allow-stale"))
}

fn assert_read_only_header_refusal(fixture: &FixtureWorkspace, command: &[&str], label: &str) {
    for explicit_flags in [false, true] {
        let before = retained_tree_bytes(&fixture.beads_dir);
        let mut args = command.to_vec();
        args.push("--json");
        if explicit_flags {
            args.extend(["--no-auto-import", "--no-auto-flush"]);
        }
        let run = run_br(
            &fixture.workspace,
            args,
            &format!("{label}_explicit_{explicit_flags}"),
        );
        assert_eq!(run.status.code(), Some(7), "{label}: {run:?}");
        let error: Value = serde_json::from_str(&run.stdout)
            .unwrap_or_else(|error| panic!("{label}: expected one JSON error: {error}; {run:?}"));
        assert_eq!(error["error"]["code"], "CONFIG_ERROR", "{label}: {error}");
        let message = error["error"]["message"]
            .as_str()
            .expect("read-only refusal");
        for detail in [
            "Read-only storage open refused for",
            "writable recovery and schema changes are disabled",
            "br doctor --json",
        ] {
            assert!(
                message.contains(detail),
                "{label}: missing {detail:?}: {message}"
            );
        }
        assert!(
            message.contains(&current_database_path(fixture).display().to_string()),
            "{label}: refusal must identify the untouched primary: {message}"
        );
        assert_read_only_source_unchanged(fixture, &before);
    }
}

fn first_issue_id(list_json: &Value) -> String {
    list_json["issues"]
        .as_array()
        .and_then(|issues| issues.first())
        .and_then(|issue| issue["id"].as_str())
        .map(str::to_string)
        .expect("list output should contain at least one issue id")
}

fn first_issue_id_from_jsonl(jsonl_path: &Path) -> String {
    let contents = fs::read_to_string(jsonl_path).expect("read jsonl");
    contents
        .lines()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
        .and_then(|issue| issue["id"].as_str().map(str::to_string))
        .expect("fixture jsonl should contain at least one valid issue id")
}

fn create_issue_id(create_json: &Value) -> String {
    if let Some(created) = create_json["created"]
        .as_array()
        .and_then(|created| created.first())
    {
        return created["id"]
            .as_str()
            .map(str::to_string)
            .expect("created entry should contain id");
    }
    create_json["id"]
        .as_str()
        .map(str::to_string)
        .expect("create output should contain id")
}

fn assert_custom_path_resolution(fixture: &FixtureWorkspace, surface: &str, json: &Value) {
    if fixture.metadata.name != "metadata_custom_paths" {
        return;
    }

    let expected_db_path = fixture.beads_dir.join("custom.db");
    let expected_jsonl_path = fixture.beads_dir.join("custom.jsonl");
    let surface_name = match surface {
        "where" => "where",
        "info" => "info",
        other => unreachable!("unsupported custom-path surface '{other}'"),
    };

    assert!(
        json["database_path"]
            .as_str()
            .is_some_and(|path| path == expected_db_path.display().to_string()),
        "{surface_name} should resolve custom database path: {json}"
    );
    assert!(
        json["jsonl_path"]
            .as_str()
            .is_some_and(|path| path == expected_jsonl_path.display().to_string()),
        "{surface_name} should resolve custom JSONL path: {json}"
    );
}

fn assert_doctor_clean_surface(fixture: &FixtureWorkspace, context: &str, json: &Value) {
    assert_eq!(
        json["ok"],
        Value::Bool(true),
        "{context} should be clean: {json}"
    );
    assert_doctor_reliability_audit(fixture, context, json);
}

fn reliability_audit_anomalies<'a>(
    fixture: &FixtureWorkspace,
    context: &str,
    json: &'a Value,
) -> &'a Vec<Value> {
    static EMPTY_ANOMALIES: std::sync::OnceLock<Vec<Value>> = std::sync::OnceLock::new();

    let workspace_health = json["workspace_health"].as_str().unwrap_or("");
    assert!(
        !workspace_health.is_empty(),
        "{context} should include workspace_health: {json}"
    );

    let audit = &json["reliability_audit"];
    assert!(
        audit.is_object(),
        "{context} should include reliability_audit: {json}"
    );
    assert_eq!(
        audit["source"].as_str(),
        Some("doctor.inspect"),
        "{context} should identify doctor.inspect as reliability audit source: {json}"
    );
    assert_eq!(
        audit["health"].as_str(),
        Some(workspace_health),
        "{context} should keep workspace_health and reliability_audit.health aligned: {json}"
    );

    let anomalies = if let Some(anomalies) = audit["anomalies"].as_array() {
        anomalies
    } else {
        assert!(
            context.len() == usize::MAX,
            "{context} reliability_audit.anomalies should be an array: {json}"
        );
        EMPTY_ANOMALIES.get_or_init(Vec::new)
    };
    assert_eq!(
        audit["anomaly_count"].as_u64(),
        Some(anomalies.len() as u64),
        "{context} should keep anomaly_count aligned with anomaly array length: {json}"
    );

    for anomaly in anomalies {
        assert!(
            anomaly["code"]
                .as_str()
                .is_some_and(|code| !code.is_empty()),
            "{context} anomaly should include a stable code: {anomaly}"
        );
        assert!(
            anomaly["severity"]
                .as_str()
                .is_some_and(|severity| matches!(severity, "degraded" | "recoverable" | "unsafe")),
            "{context} anomaly should include a non-healthy severity: {anomaly}"
        );
        assert!(
            anomaly["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty()),
            "{context} anomaly should include an operator-facing message: {anomaly}"
        );
    }

    if matches!(
        fixture.metadata.expected_classification.as_str(),
        "degraded" | "recoverable" | "unsafe"
    ) {
        assert!(
            !anomalies.is_empty(),
            "{context} should expose at least one diagnostic anomaly for {:?}: {json}",
            fixture.metadata.expected_classification
        );
    }

    anomalies
}

fn assert_doctor_reliability_audit(fixture: &FixtureWorkspace, context: &str, json: &Value) {
    let anomalies = reliability_audit_anomalies(fixture, context, json);
    let has_code = |code: &str| {
        anomalies
            .iter()
            .any(|anomaly| anomaly["code"].as_str() == Some(code))
    };

    match fixture.metadata.family.as_str() {
        "sidecar_mismatch" => {
            let sidecar_message = doctor_check(json, "db.sidecars")["message"]
                .as_str()
                .unwrap_or("");
            assert!(
                has_code("sidecar_mismatch")
                    || has_code("database_corrupt")
                    || sidecar_message.contains("expected for frankensqlite"),
                "{context} should surface a real sidecar fault or explicitly classify the WAL-only family as expected for FrankenSQLite: {json}"
            );
        }
        "malformed_jsonl" => {
            assert!(
                has_code("jsonl_conflict_markers"),
                "{context} should surface JSONL conflict marker diagnostics: {json}"
            );
        }
        "drift" => {
            assert!(
                has_code("db_jsonl_count_mismatch"),
                "{context} should surface DB/JSONL drift diagnostics: {json}"
            );
            if fixture.metadata.name == "db_jsonl_disagreement" {
                let counts = doctor_check(json, "counts.db_vs_jsonl");
                assert_eq!(
                    counts["status"].as_str(),
                    Some("warn"),
                    "db_jsonl_disagreement should warn on DB/JSONL drift: {json}"
                );
            }
        }
        "legacy_schema_drift" => {
            assert!(
                has_code("duplicate_config_keys"),
                "{context} should surface duplicate config diagnostics: {json}"
            );
        }
        "corrupt_db" | "recovery_debris" => {
            assert!(
                has_code("database_not_sqlite") || has_code("database_corrupt"),
                "{context} should surface malformed database diagnostics: {json}"
            );
        }
        _ => {}
    }
}

fn assert_repair_applied_surface(context: &str, json: &Value) {
    assert_eq!(
        json["repaired"],
        Value::Bool(true),
        "{context} should apply repair: {json}"
    );
    assert_eq!(
        json["verified"],
        Value::Bool(true),
        "{context} should verify the repair: {json}"
    );
    assert_eq!(
        json["post_repair"]["ok"],
        Value::Bool(true),
        "{context} should leave the workspace healthy: {json}"
    );
}

fn assert_partial_repair_surface(fixture: &FixtureWorkspace, run: &BrRun, context: &str) {
    assert_eq!(run.status.code(), Some(2), "{context}: {run:?}");
    let json: Value = serde_json::from_str(&run.stdout).unwrap_or_else(|error| {
        panic!("{context}: partial repair must emit one JSON result: {error}; {run:?}")
    });
    assert_eq!(json["repaired"], true, "{context}: {json}");
    assert_eq!(json["database_verified"], true, "{context}: {json}");
    assert_eq!(json["preservation_verified"], false, "{context}: {json}");
    assert_eq!(json["verified"], false, "{context}: {json}");
    assert_eq!(json["post_repair"]["ok"], false, "{context}: {json}");
    assert_eq!(
        json["post_repair"]["workspace_health"], "unsafe",
        "{context}: {json}"
    );
    let audit = &json["post_repair"]["reliability_audit"];
    assert_eq!(
        audit["source"], "doctor.jsonl_rebuild.post_repair",
        "{context}: {json}"
    );
    assert_eq!(audit["health"], "unsafe", "{context}: {json}");
    assert!(
        audit["anomalies"]
            .as_array()
            .expect("post-repair anomaly audit")
            .iter()
            .any(|anomaly| anomaly["code"] == "preservation_unverified"),
        "{context}: {json}"
    );
    assert_eq!(json["code"], "fix_partial", "{context}: {json}");
    assert_eq!(json["exit_code"], 2, "{context}: {json}");
    assert_eq!(
        json["recovery_audit"]["outcome"], "verification_failed",
        "{context}: {json}"
    );
    assert!(
        json["dirty_preservation_warnings"]
            .as_array()
            .expect("unavailable preservation warnings")
            .iter()
            .any(|warning| warning
                .as_str()
                .is_some_and(|message| message.contains("could not be opened"))),
        "{context}: malformed original database must have unavailable preservation: {json}"
    );
    let marker = Path::new(
        json["recovery_failure_marker"]
            .as_str()
            .expect("failure marker path"),
    );
    assert!(marker.is_file(), "{context}: {}", marker.display());
    assert!(
        marker.starts_with(fixture.beads_dir.join(".br_recovery")),
        "{context}: {json}"
    );
    let receipt: Value =
        serde_json::from_slice(&fs::read(marker).expect("retained failure marker"))
            .expect("valid failure marker JSON");
    assert_eq!(
        receipt["outcome"], "verification_failed",
        "{context}: {receipt}"
    );
    assert_eq!(
        receipt["workspace_health"], "unsafe",
        "{context}: {receipt}"
    );
    for field in [
        "dirty_preservation_warnings",
        "history_preservation_warnings",
    ] {
        assert_eq!(receipt[field], json[field], "{context}: {receipt}");
    }
    let source = fixture
        .preservation_evidence
        .as_ref()
        .expect("original fixture evidence");
    let recovery = retained_tree_bytes(&fixture.beads_dir.join(".br_recovery"));
    assert!(
        recovery
            .values()
            .any(|bytes| bytes == &source.source_bytes[&current_database_path(fixture)]),
        "{context}: partial repair must retain the malformed original database"
    );
    for (path, bytes) in &source.recovery_bytes {
        assert_eq!(
            recovery.get(path),
            Some(bytes),
            "{context}: previous recovery evidence changed"
        );
    }
    let jsonl = fixture.beads_dir.join("issues.jsonl");
    assert_eq!(
        fs::read(&jsonl).expect("retained source JSONL"),
        source.source_bytes[&jsonl]
    );
    assert_sqlite_header(&current_database_path(fixture), context);
}

fn assert_repeated_repair_refusal(fixture: &FixtureWorkspace, run: &BrRun, context: &str) {
    assert_eq!(run.status.code(), Some(4), "{context}: {run:?}");
    let json: Value = serde_json::from_str(&run.stdout).unwrap_or_else(|error| {
        panic!("{context}: repeated repair must emit one refusal result: {error}; {run:?}")
    });
    assert_eq!(json["ok"], false, "{context}: {json}");
    assert_eq!(json["code"], "refused_unsafe", "{context}: {json}");
    assert_eq!(json["exit_code"], 4, "{context}: {json}");
    assert_eq!(json["verified"], false, "{context}: {json}");
    assert_eq!(
        json["recovery_audit"]["outcome"], "refused",
        "{context}: {json}"
    );
    assert!(
        json["message"]
            .as_str()
            .is_some_and(|message| message.contains("--allow-repeated-repair")),
        "{context}: repeated repair must identify its explicit override: {json}"
    );
    fixture
        .preservation_evidence
        .as_ref()
        .expect("prior failed repair evidence")
        .assert_unchanged(fixture);
}

fn assert_status_surface(
    context: &str,
    json: &Value,
    expected_jsonl_newer: bool,
    expected_db_newer: bool,
) {
    assert_eq!(
        json["jsonl_newer"],
        Value::Bool(expected_jsonl_newer),
        "{context} reported unexpected jsonl_newer: {json}"
    );
    assert_eq!(
        json["db_newer"],
        Value::Bool(expected_db_newer),
        "{context} reported unexpected db_newer: {json}"
    );
}

fn assert_surface_outcome(
    fixture: &FixtureWorkspace,
    surface: &str,
    outcome: WorkspaceFailureCommandOutcome,
) {
    let run = run_surface(fixture, surface);
    let context = format!("{} {surface}", fixture.metadata.name);

    match outcome {
        WorkspaceFailureCommandOutcome::Success => {
            assert!(run.status.success(), "{context} failed: {}", run.stderr);
            let json = parse_stdout_json(&run, &context);
            if matches!(surface, "where" | "info") {
                assert_custom_path_resolution(fixture, surface, &json);
            }
        }
        WorkspaceFailureCommandOutcome::SuccessWithAutoRecovery => {
            assert!(run.status.success(), "{context} failed: {}", run.stderr);
            let _json = parse_stdout_json(&run, &context);
            assert_sqlite_header(&resolved_database_path(fixture, "resolved_db"), &context);
        }
        WorkspaceFailureCommandOutcome::DoctorClean => {
            assert!(
                run.status.success(),
                "{context} failed\nstdout={}\nstderr={}",
                run.stdout,
                run.stderr
            );
            let json = parse_stdout_json(&run, &context);
            assert_doctor_clean_surface(fixture, &context, &json);
        }
        WorkspaceFailureCommandOutcome::ReportsErrors => {
            assert!(
                !run.status.success(),
                "{context} should report errors\nstdout={}\nstderr={}",
                run.stdout,
                run.stderr
            );
            let json = parse_stdout_json(&run, &context);
            assert_eq!(
                json["ok"],
                Value::Bool(false),
                "{context} should be unhealthy: {json}"
            );
            assert_doctor_reliability_audit(fixture, &context, &json);
        }
        WorkspaceFailureCommandOutcome::RepairApplied => {
            assert!(run.status.success(), "{context} failed: {}", run.stderr);
            let json = parse_stdout_json(&run, &context);
            assert_repair_applied_surface(&context, &json);
        }
        WorkspaceFailureCommandOutcome::RepairPartial => {
            assert_partial_repair_surface(fixture, &run, &context);
        }
        WorkspaceFailureCommandOutcome::RepairNoop => {
            assert!(run.status.success(), "{context} failed: {}", run.stderr);
            let json = parse_stdout_json(&run, &context);
            assert_eq!(
                json["repaired"],
                Value::Bool(false),
                "{context} should report a repair noop: {json}"
            );
        }
        WorkspaceFailureCommandOutcome::StatusInSync => {
            assert!(run.status.success(), "{context} failed: {}", run.stderr);
            let json = parse_stdout_json(&run, &context);
            assert_status_surface(&context, &json, false, false);
        }
        WorkspaceFailureCommandOutcome::StatusJsonlNewer => {
            assert!(run.status.success(), "{context} failed: {}", run.stderr);
            let json = parse_stdout_json(&run, &context);
            assert_status_surface(&context, &json, true, false);
        }
        WorkspaceFailureCommandOutcome::StatusDiverged => {
            assert!(run.status.success(), "{context} failed: {}", run.stderr);
            let json = parse_stdout_json(&run, &context);
            assert_status_surface(&context, &json, true, true);
        }
        WorkspaceFailureCommandOutcome::StatusDbNewer => {
            assert!(run.status.success(), "{context} failed: {}", run.stderr);
            let json = parse_stdout_json(&run, &context);
            assert_status_surface(&context, &json, false, true);
        }
        WorkspaceFailureCommandOutcome::FailsPrefixMismatch => {
            assert_config_error(&run, "Prefix mismatch", &context);
        }
        WorkspaceFailureCommandOutcome::FailsConflictMarkers => {
            assert_config_error(&run, "conflict marker", &context);
        }
        WorkspaceFailureCommandOutcome::FailsInvalidJson => {
            assert_config_error(&run, "invalid issue record", &context);
        }
        WorkspaceFailureCommandOutcome::FailsRepeatedRepair => {
            assert_repeated_repair_refusal(fixture, &run, &context);
        }
        WorkspaceFailureCommandOutcome::FailsUnflushedPreservation => {
            assert_unflushed_preservation_refusal(fixture, &run, &context);
        }
    }
}

fn assert_core_read_success(fixture: &FixtureWorkspace) {
    let observational_refusal = expects_observational_read_import_refusal(fixture);

    let list_workspace = fixture_workspace(&fixture.metadata.name);
    let list_json = if observational_refusal {
        assert_read_only_import_refusal(
            &list_workspace,
            &["list"],
            &surface_label(&fixture.metadata.name, "core_list"),
        )
    } else {
        let list = run_br(
            &list_workspace.workspace,
            ["list", "--json"],
            &surface_label(&fixture.metadata.name, "core_list"),
        );
        assert!(
            list.status.success(),
            "{} list --json failed: {}",
            fixture.metadata.name,
            list.stderr
        );
        parse_stdout_json(&list, &format!("{} core list", fixture.metadata.name))
    };
    let issue_id = first_issue_id(&list_json);

    let ready_workspace = fixture_workspace(&fixture.metadata.name);
    if observational_refusal {
        let _ready_json = assert_read_only_import_refusal(
            &ready_workspace,
            &["ready"],
            &surface_label(&fixture.metadata.name, "core_ready"),
        );
    } else {
        let ready = run_br(
            &ready_workspace.workspace,
            ["ready", "--json"],
            &surface_label(&fixture.metadata.name, "core_ready"),
        );
        assert!(
            ready.status.success(),
            "{} ready --json failed: {}",
            fixture.metadata.name,
            ready.stderr
        );
        let _ready_json =
            parse_stdout_json(&ready, &format!("{} core ready", fixture.metadata.name));
    }

    let show_workspace = fixture_workspace(&fixture.metadata.name);
    if observational_refusal {
        let _show_json = assert_read_only_import_refusal(
            &show_workspace,
            &["show", &issue_id],
            &surface_label(&fixture.metadata.name, "core_show"),
        );
    } else {
        let show = run_br(
            &show_workspace.workspace,
            ["show", &issue_id, "--json"],
            &surface_label(&fixture.metadata.name, "core_show"),
        );
        assert!(
            show.status.success(),
            "{} show --json failed: {}",
            fixture.metadata.name,
            show.stderr
        );
        let _show_json = parse_stdout_json(&show, &format!("{} core show", fixture.metadata.name));
    }

    if fixture
        .metadata
        .outcome_for("startup/open")
        .is_some_and(|outcome| outcome == WorkspaceFailureCommandOutcome::SuccessWithAutoRecovery)
    {
        assert_sqlite_header(
            &resolved_database_path(&show_workspace, "core_resolved_db"),
            &format!("{} core show", fixture.metadata.name),
        );
    }
}

fn assert_core_read_failure(
    fixture: &FixtureWorkspace,
    where_json: &Value,
    failure: WorkspaceFailureCommandOutcome,
) {
    if failure == WorkspaceFailureCommandOutcome::FailsUnflushedPreservation {
        let issue_id = first_issue_id_from_jsonl(&fixture.beads_dir.join("issues.jsonl"));
        for (command, label) in [
            (vec!["list"], "core_list_read_only"),
            (vec!["ready"], "core_ready_read_only"),
            (vec!["show", &issue_id], "core_show_read_only"),
            (vec!["sync", "--status"], "core_status_read_only"),
        ] {
            let workspace = fixture_workspace(&fixture.metadata.name);
            assert_read_only_header_refusal(
                &workspace,
                &command,
                &surface_label(&fixture.metadata.name, label),
            );
        }
        return;
    }
    let list_workspace = fixture_workspace(&fixture.metadata.name);
    assert_surface_outcome(&list_workspace, "startup/open", failure);

    let ready_workspace = fixture_workspace(&fixture.metadata.name);
    let ready = run_br(
        &ready_workspace.workspace,
        ["ready", "--json"],
        &surface_label(&fixture.metadata.name, "core_ready_fail"),
    );
    match failure {
        WorkspaceFailureCommandOutcome::FailsPrefixMismatch => {
            assert_config_error(
                &ready,
                "Prefix mismatch",
                &format!("{} core ready", fixture.metadata.name),
            );
        }
        WorkspaceFailureCommandOutcome::FailsConflictMarkers => {
            assert_config_error(
                &ready,
                "conflict marker",
                &format!("{} core ready", fixture.metadata.name),
            );
        }
        _ => unreachable!(),
    }

    let jsonl_path = where_json["jsonl_path"]
        .as_str()
        .map(PathBuf::from)
        .expect("where jsonl_path");
    let issue_id = first_issue_id_from_jsonl(&jsonl_path);
    let show_workspace = fixture_workspace(&fixture.metadata.name);
    let show = run_br(
        &show_workspace.workspace,
        ["show", &issue_id, "--json"],
        &surface_label(&fixture.metadata.name, "core_show_fail"),
    );
    match failure {
        WorkspaceFailureCommandOutcome::FailsPrefixMismatch => {
            assert_config_error(
                &show,
                "Prefix mismatch",
                &format!("{} core show", fixture.metadata.name),
            );
        }
        WorkspaceFailureCommandOutcome::FailsConflictMarkers => {
            assert_config_error(
                &show,
                "conflict marker",
                &format!("{} core show", fixture.metadata.name),
            );
        }
        _ => unreachable!(),
    }
}

fn assert_core_write_success(
    fixture: &FixtureWorkspace,
    create: &BrRun,
    expected_create: WorkspaceFailureCommandOutcome,
) {
    let create_json = parse_stdout_json(create, &format!("{} core create", fixture.metadata.name));
    let issue_id = create_issue_id(&create_json);
    if expected_create == WorkspaceFailureCommandOutcome::SuccessWithAutoRecovery {
        assert_sqlite_header(
            &resolved_database_path(fixture, "core_create_resolved_db"),
            &format!("{} core create", fixture.metadata.name),
        );
    }

    if fixture.metadata.outcome_for("sync --import-only")
        == Some(WorkspaceFailureCommandOutcome::FailsConflictMarkers)
    {
        let _show_json = assert_read_only_import_refusal(
            fixture,
            &["show", &issue_id],
            &surface_label(&fixture.metadata.name, "core_show_created"),
        );
    } else {
        let show = run_br(
            &fixture.workspace,
            ["show", &issue_id, "--json"],
            &surface_label(&fixture.metadata.name, "core_show_created"),
        );
        assert!(
            show.status.success(),
            "{} show after create failed: {}",
            fixture.metadata.name,
            show.stderr
        );
        let _show_json = parse_stdout_json(
            &show,
            &format!("{} core show after create", fixture.metadata.name),
        );
    }

    let update = run_br(
        &fixture.workspace,
        ["update", &issue_id, "--status", "in_progress", "--json"],
        &surface_label(&fixture.metadata.name, "core_update"),
    );
    assert!(
        update.status.success(),
        "{} update failed: {}",
        fixture.metadata.name,
        update.stderr
    );

    let label_add = run_br(
        &fixture.workspace,
        ["label", "add", &issue_id, "replay-probe", "--json"],
        &surface_label(&fixture.metadata.name, "core_label"),
    );
    assert!(
        label_add.status.success(),
        "{} label add failed: {}",
        fixture.metadata.name,
        label_add.stderr
    );

    let comment = run_br(
        &fixture.workspace,
        ["comments", "add", &issue_id, "Replay note", "--json"],
        &surface_label(&fixture.metadata.name, "core_comment"),
    );
    assert!(
        comment.status.success(),
        "{} comments add failed: {}",
        fixture.metadata.name,
        comment.stderr
    );

    let close = run_br(
        &fixture.workspace,
        ["close", &issue_id, "--reason", "Replay close", "--json"],
        &surface_label(&fixture.metadata.name, "core_close"),
    );
    assert!(
        close.status.success(),
        "{} close failed: {}",
        fixture.metadata.name,
        close.stderr
    );

    let reopen = run_br(
        &fixture.workspace,
        ["reopen", &issue_id, "--json"],
        &surface_label(&fixture.metadata.name, "core_reopen"),
    );
    assert!(
        reopen.status.success(),
        "{} reopen failed: {}",
        fixture.metadata.name,
        reopen.stderr
    );

    let delete = run_br(
        &fixture.workspace,
        ["delete", &issue_id, "--json"],
        &surface_label(&fixture.metadata.name, "core_delete"),
    );
    assert!(
        delete.status.success(),
        "{} delete failed: {}",
        fixture.metadata.name,
        delete.stderr
    );
}

fn assert_core_write_failure(
    fixture: &FixtureWorkspace,
    create: &BrRun,
    expected_create: WorkspaceFailureCommandOutcome,
) {
    match expected_create {
        WorkspaceFailureCommandOutcome::FailsPrefixMismatch => {
            assert_config_error(
                create,
                "Prefix mismatch",
                &format!("{} core create", fixture.metadata.name),
            );
        }
        WorkspaceFailureCommandOutcome::FailsConflictMarkers => {
            assert_config_error(
                create,
                "conflict marker",
                &format!("{} core create", fixture.metadata.name),
            );
        }
        WorkspaceFailureCommandOutcome::FailsUnflushedPreservation => {
            assert_unflushed_preservation_refusal(
                fixture,
                create,
                &format!("{} core create", fixture.metadata.name),
            );
        }
        other => unreachable!(
            "{} has unsupported create outcome for core write replay: {:?}",
            fixture.metadata.name, other
        ),
    }
}

#[test]
fn workspace_failure_replay_manifest_expectations_hold_on_fresh_copies() {
    let _guard = common::workspace_replay_test_guard();
    let _log =
        common::test_log("workspace_failure_replay_manifest_expectations_hold_on_fresh_copies");
    let fixtures = list_workspace_failure_fixtures().expect("fixture catalog");

    for fixture in fixtures {
        for expectation in &fixture.metadata.expected_command_outcomes {
            let workspace = fixture_workspace(&fixture.metadata.name);
            // Status is observational even when the historical manifest
            // classifies this malformed workspace as unsafe for recovery.
            if expectation.outcome == WorkspaceFailureCommandOutcome::FailsUnflushedPreservation
                && expectation.surface == "sync --status"
            {
                assert_read_only_header_refusal(
                    &workspace,
                    &["sync", "--status"],
                    &surface_label(&fixture.metadata.name, &expectation.surface),
                );
            } else if expectation.surface == "startup/open"
                && expectation.outcome == WorkspaceFailureCommandOutcome::Success
                && expects_observational_read_import_refusal(&workspace)
            {
                let _list_json = assert_read_only_import_refusal(
                    &workspace,
                    &["list"],
                    &surface_label(&fixture.metadata.name, &expectation.surface),
                );
            } else {
                assert_surface_outcome(&workspace, &expectation.surface, expectation.outcome);
            }
        }
    }
}

#[test]
fn workspace_failure_replay_doctor_reliability_audit_matches_fixture_posture() {
    let _guard = common::workspace_replay_test_guard();
    let _log = common::test_log(
        "workspace_failure_replay_doctor_reliability_audit_matches_fixture_posture",
    );
    let fixtures = list_workspace_failure_fixtures().expect("fixture catalog");

    for fixture in fixtures {
        if fixture.metadata.outcome_for("doctor").is_none() {
            continue;
        }

        let workspace = fixture_workspace(&fixture.metadata.name);
        let doctor = run_surface(&workspace, "doctor");
        let context = format!("{} doctor", fixture.metadata.name);
        let json = parse_stdout_json(&doctor, &context);
        assert_doctor_reliability_audit(&workspace, &context, &json);
    }
}

#[test]
fn workspace_failure_replay_core_read_surfaces_match_expected_posture() {
    let _guard = common::workspace_replay_test_guard();
    let _log =
        common::test_log("workspace_failure_replay_core_read_surfaces_match_expected_posture");
    let fixtures = list_workspace_failure_fixtures().expect("fixture catalog");

    for fixture in fixtures {
        let where_workspace = fixture_workspace(&fixture.metadata.name);
        let where_before = where_workspace
            .preservation_evidence
            .as_ref()
            .map(|_| retained_tree_bytes(&where_workspace.beads_dir));
        let where_run = run_br(
            &where_workspace.workspace,
            ["where", "--json"],
            &surface_label(&fixture.metadata.name, "core_where"),
        );
        assert!(
            where_run.status.success(),
            "{} where --json failed: {}",
            fixture.metadata.name,
            where_run.stderr
        );
        let where_json =
            parse_stdout_json(&where_run, &format!("{} core where", fixture.metadata.name));
        if let Some(before) = &where_before {
            assert_read_only_source_unchanged(&where_workspace, before);
        }

        let info_workspace = fixture_workspace(&fixture.metadata.name);
        let info_before = info_workspace
            .preservation_evidence
            .as_ref()
            .map(|_| retained_tree_bytes(&info_workspace.beads_dir));
        let info = run_br(
            &info_workspace.workspace,
            ["info", "--json"],
            &surface_label(&fixture.metadata.name, "core_info"),
        );
        assert!(
            info.status.success(),
            "{} info --json failed: {}",
            fixture.metadata.name,
            info.stderr
        );
        let _info_json = parse_stdout_json(&info, &format!("{} core info", fixture.metadata.name));
        if let Some(before) = &info_before {
            assert_read_only_source_unchanged(&info_workspace, before);
        }

        match fixture
            .metadata
            .outcome_for("startup/open")
            .expect("startup/open expectation")
        {
            WorkspaceFailureCommandOutcome::Success
            | WorkspaceFailureCommandOutcome::SuccessWithAutoRecovery => {
                assert_core_read_success(&where_workspace);
            }
            WorkspaceFailureCommandOutcome::FailsPrefixMismatch
            | WorkspaceFailureCommandOutcome::FailsConflictMarkers
            | WorkspaceFailureCommandOutcome::FailsUnflushedPreservation => {
                let failure = fixture
                    .metadata
                    .outcome_for("startup/open")
                    .expect("startup/open failure");
                assert_core_read_failure(&where_workspace, &where_json, failure);
            }
            other => unreachable!(
                "{} has unsupported startup/open outcome for core read replay: {:?}",
                fixture.metadata.name, other
            ),
        }
    }
}

#[test]
fn workspace_failure_replay_core_write_surfaces_match_expected_posture() {
    let _guard = common::workspace_replay_test_guard();
    let _log =
        common::test_log("workspace_failure_replay_core_write_surfaces_match_expected_posture");
    let fixtures = list_workspace_failure_fixtures().expect("fixture catalog");

    for fixture in fixtures {
        let expected_create = fixture
            .metadata
            .outcome_for("create")
            .expect("create expectation");
        let workspace = fixture_workspace(&fixture.metadata.name);
        let mut args = vec!["create", "Replay write probe", "--json"];
        if expected_create == WorkspaceFailureCommandOutcome::FailsUnflushedPreservation {
            args.extend(["--no-auto-import", "--no-auto-flush"]);
        }
        let create = run_br(
            &workspace.workspace,
            args,
            &surface_label(&fixture.metadata.name, "core_create"),
        );

        match expected_create {
            WorkspaceFailureCommandOutcome::Success
            | WorkspaceFailureCommandOutcome::SuccessWithAutoRecovery => {
                assert!(
                    create.status.success(),
                    "{} create failed: {}",
                    fixture.metadata.name,
                    create.stderr
                );
                assert_core_write_success(&workspace, &create, expected_create);
            }
            WorkspaceFailureCommandOutcome::FailsPrefixMismatch
            | WorkspaceFailureCommandOutcome::FailsConflictMarkers
            | WorkspaceFailureCommandOutcome::FailsUnflushedPreservation => {
                assert_core_write_failure(&workspace, &create, expected_create);
            }
            other => unreachable!(
                "{} has unsupported create outcome for core write replay: {:?}",
                fixture.metadata.name, other
            ),
        }
    }
}

fn infer_classification(metadata: &WorkspaceFailureFixtureMetadata) -> &'static str {
    let startup = metadata.outcome_for("startup/open");
    let doctor = metadata.outcome_for("doctor");
    let create = metadata.outcome_for("create");
    let sync_status = metadata.outcome_for("sync --status");

    let startup_fails = matches!(
        startup,
        Some(
            WorkspaceFailureCommandOutcome::FailsPrefixMismatch
                | WorkspaceFailureCommandOutcome::FailsConflictMarkers
                | WorkspaceFailureCommandOutcome::FailsInvalidJson
                | WorkspaceFailureCommandOutcome::FailsUnflushedPreservation
        )
    );
    let startup_needs_recovery = matches!(
        startup,
        Some(WorkspaceFailureCommandOutcome::SuccessWithAutoRecovery)
    );
    let doctor_reports_errors =
        matches!(doctor, Some(WorkspaceFailureCommandOutcome::ReportsErrors));
    let sync_shows_drift = matches!(
        sync_status,
        Some(
            WorkspaceFailureCommandOutcome::StatusJsonlNewer
                | WorkspaceFailureCommandOutcome::StatusDiverged
        )
    );

    if startup_fails {
        return "unsafe";
    }
    if startup_needs_recovery {
        return "recoverable";
    }
    if doctor_reports_errors || sync_shows_drift {
        return "degraded";
    }
    match (startup, create) {
        (
            Some(WorkspaceFailureCommandOutcome::Success),
            Some(WorkspaceFailureCommandOutcome::Success),
        ) if !doctor_reports_errors && !sync_shows_drift => {
            if matches!(doctor, Some(WorkspaceFailureCommandOutcome::DoctorClean))
                && matches!(
                    sync_status,
                    Some(WorkspaceFailureCommandOutcome::StatusInSync) | None
                )
            {
                "healthy"
            } else {
                "usable"
            }
        }
        _ => "unknown",
    }
}

#[test]
fn workspace_failure_replay_classification_coherence() {
    let _guard = common::workspace_replay_test_guard();
    let _log = common::test_log("workspace_failure_replay_classification_coherence");
    let fixtures = list_workspace_failure_fixtures().expect("fixture catalog");

    assert!(
        !fixtures.is_empty(),
        "fixture catalog should contain at least one fixture"
    );

    let valid_classifications = ["healthy", "usable", "degraded", "recoverable", "unsafe"];

    for fixture in &fixtures {
        let declared = &fixture.metadata.expected_classification;
        assert!(
            valid_classifications.contains(&declared.as_str()),
            "{}: declared classification '{}' is not in the valid set {:?}",
            fixture.metadata.name,
            declared,
            valid_classifications
        );

        let inferred = infer_classification(&fixture.metadata);
        assert_eq!(
            declared.as_str(),
            inferred,
            "{}: declared classification '{}' does not match inferred '{}' from surface outcomes \
             (startup/open={:?}, doctor={:?}, create={:?})",
            fixture.metadata.name,
            declared,
            inferred,
            fixture.metadata.outcome_for("startup/open"),
            fixture.metadata.outcome_for("doctor"),
            fixture.metadata.outcome_for("create"),
        );
    }

    let families: std::collections::HashSet<&str> = fixtures
        .iter()
        .map(|f| f.metadata.expected_classification.as_str())
        .collect();
    assert!(
        families.len() >= 3,
        "fixture corpus should cover at least 3 distinct classification levels, got: {:?}",
        families
    );
}
