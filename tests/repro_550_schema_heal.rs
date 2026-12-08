//! GH #550: authorizing backup-only retention must not discard recoverable work.
//!
//! The old discard flag cannot authorize an unreviewed rebuild that moves
//! audit/configuration records out of the active database. These released
//! schema-4 fixtures keep their original events and metadata throughout.
//!
//! Released schema 4 is a reviewed migration source (#585), so heal upgrades
//! these fixtures in place, with or without the flag, and keeps the exact
//! source files in a recovery bundle. The flag still removes nothing: every
//! original cell and hidden rowid stays in the active database, and
//! issues.jsonl is left as it was.

mod common;

use beads_rust::franken_sync::{Connection, SqliteValue};
use beads_rust::storage::schema::CURRENT_SCHEMA_VERSION;
use common::cli::{BrWorkspace, run_br};
use flate2::read::GzDecoder;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

type Cells = BTreeMap<String, Vec<Vec<SqliteValue>>>;

fn install_fixture(workspace: &BrWorkspace) -> PathBuf {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/schema_migration");
    let beads_dir = workspace.root.join(".beads");
    fs::create_dir_all(&beads_dir).expect("create .beads");
    let input = fs::File::open(fixtures.join("schema4_v0127_db_only.db.gz")).expect("fixture");
    let mut bytes = Vec::new();
    GzDecoder::new(input)
        .read_to_end(&mut bytes)
        .expect("decompress fixture");
    assert_eq!(u32::from_be_bytes(bytes[60..64].try_into().unwrap()), 4);
    let db_path = beads_dir.join("beads.db");
    fs::write(&db_path, bytes).expect("install database");
    fs::copy(
        fixtures.join("schema4_v0127.issues.jsonl"),
        beads_dir.join("issues.jsonl"),
    )
    .expect("install export");
    fs::write(beads_dir.join("config.yaml"), "issue_prefix: leg\n").expect("config");
    db_path
}

fn seed_relations(db_path: &Path, orphan: bool, unreadable: bool) {
    let conn = Connection::open(db_path.to_string_lossy().into_owned()).expect("open fixture");
    for sql in [
        "PRAGMA foreign_keys = OFF",
        "INSERT INTO labels (issue_id, label) VALUES ('leg-u4i', 'unflushed-label')",
        "INSERT INTO comments (issue_id, author, text, created_at) \
         VALUES ('leg-u4i', 'agent', 'unflushed comment', '2026-01-01 00:00:00')",
        "INSERT INTO dependencies (issue_id, depends_on_id, type, created_at, created_by) \
         VALUES ('leg-u4i', 'leg-n57', 'blocks', '2026-01-01 00:00:00', 'agent')",
    ] {
        conn.execute(sql).expect("seed recoverable relations");
    }
    if orphan {
        conn.execute("INSERT INTO labels (issue_id, label) VALUES ('leg-missing', 'orphan')")
            .expect("seed orphan");
    }
    if unreadable {
        conn.execute("UPDATE issues SET updated_at = 'not a timestamp' WHERE id = 'leg-n57'")
            .expect("make one payload unreadable to the legacy decoder");
    }
    conn.close().expect("close fixture");
}

fn json(stdout: &str) -> Value {
    serde_json::from_str(stdout).expect("the whole stdout must be one JSON document")
}

fn heal(workspace: &BrWorkspace, flags: &[&str], label: &str) -> Value {
    let mut args = vec!["doctor", "migrate-schema", "heal", "--json"];
    args.extend_from_slice(flags);
    let result = run_br(workspace, args, label);
    assert!(
        result.status.success(),
        "stdout={} stderr={}",
        result.stdout,
        result.stderr
    );
    json(&result.stdout)
}

/// Run `sql` against a private copy of the database and its WAL.
fn query_copy(db_path: &Path, sql: &str) -> Vec<Vec<SqliteValue>> {
    let scratch = tempfile::tempdir().unwrap();
    let copy = scratch.path().join("copy.db");
    fs::copy(db_path, &copy).unwrap();
    let wal = PathBuf::from(format!("{}-wal", db_path.display()));
    if wal.exists() {
        fs::copy(wal, scratch.path().join("copy.db-wal")).unwrap();
    }
    let conn = Connection::open(copy.to_string_lossy().into_owned()).expect("open inspection copy");
    let rows = conn
        .query(sql)
        .unwrap()
        .iter()
        .map(|row| row.values().to_vec())
        .collect();
    conn.close().expect("close inspection copy");
    rows
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// One query per source table that selects every original cell and hidden
/// rowid by the source's own column names, so columns the upgrade appends are
/// ignored. Only the derived issues.content_hash may change. Sequences are
/// keyed by name; reservations for tables the upgrade adds are not original.
fn original_cell_queries(db_path: &Path) -> BTreeMap<String, String> {
    query_copy(
        db_path,
        "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
    )
    .iter()
    .map(|row| {
        let table = row[0].as_text().unwrap().to_owned();
        let quoted = quote_identifier(&table);
        let sql = if table == "sqlite_sequence" {
            let names = query_copy(db_path, "SELECT name FROM sqlite_sequence ORDER BY name")
                .iter()
                .map(|row| format!("'{}'", row[0].as_text().unwrap().replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(",");
            format!("SELECT name, seq FROM sqlite_sequence WHERE name IN ({names}) ORDER BY name")
        } else {
            let columns = query_copy(db_path, &format!("PRAGMA table_info({quoted})"))
                .iter()
                .map(|column| column[1].as_text().unwrap().to_owned())
                .filter(|name| table != "issues" || name != "content_hash")
                .map(|name| quote_identifier(&name))
                .collect::<Vec<_>>()
                .join(", ");
            format!("SELECT rowid, {columns} FROM {quoted} ORDER BY rowid")
        };
        (table, sql)
    })
    .collect()
}

fn cells(db_path: &Path, queries: &BTreeMap<String, String>) -> Cells {
    queries
        .iter()
        .map(|(table, sql)| (table.clone(), query_copy(db_path, sql)))
        .collect()
}

/// The source family and export as they were before any heal ran.
struct Source {
    db_path: PathBuf,
    jsonl_path: PathBuf,
    db: Vec<u8>,
    wal: Option<Vec<u8>>,
    jsonl: Vec<u8>,
    queries: BTreeMap<String, String>,
    cells: Cells,
}

impl Source {
    fn capture(workspace: &BrWorkspace) -> Self {
        let beads_dir = workspace.root.join(".beads");
        let db_path = beads_dir.join("beads.db");
        let jsonl_path = beads_dir.join("issues.jsonl");
        let queries = original_cell_queries(&db_path);
        let cells = cells(&db_path, &queries);
        assert_eq!(cells["issues"].len(), 3, "fixture issues");
        assert_eq!(cells["events"].len(), 7, "fixture audit records");
        Self {
            db: fs::read(&db_path).expect("original database"),
            wal: fs::read(format!("{}-wal", db_path.display())).ok(),
            jsonl: fs::read(&jsonl_path).expect("original export"),
            db_path,
            jsonl_path,
            queries,
            cells,
        }
    }

    fn wal_path(&self) -> PathBuf {
        PathBuf::from(format!("{}-wal", self.db_path.display()))
    }

    fn assert_untouched(&self, context: &str) {
        assert_eq!(fs::read(&self.db_path).unwrap(), self.db, "{context}");
        assert_eq!(fs::read(self.wal_path()).ok(), self.wal, "{context}");
        assert_eq!(fs::read(&self.jsonl_path).unwrap(), self.jsonl, "{context}");
    }

    /// The heal upgraded in place without loss: every original cell is
    /// unchanged, issues.jsonl is untouched, and the recovery bundle holds the
    /// exact source database and WAL.
    fn assert_migrated_without_loss(&self, outcome: &Value) {
        assert_eq!(outcome["action"], "migrated", "{outcome}");
        assert_eq!(outcome["from_version"], 4, "{outcome}");
        assert_eq!(outcome["to_version"], CURRENT_SCHEMA_VERSION, "{outcome}");
        assert_eq!(
            query_copy(&self.db_path, "PRAGMA user_version")[0][0].as_integer(),
            Some(i64::from(CURRENT_SCHEMA_VERSION)),
            "the active database must be the upgraded one"
        );
        assert_eq!(
            cells(&self.db_path, &self.queries),
            self.cells,
            "migration changed original records"
        );
        assert_eq!(
            fs::read(&self.jsonl_path).unwrap(),
            self.jsonl,
            "heal rewrote issues.jsonl"
        );
        let backup = fs::canonicalize(outcome["backup"].as_str().expect("backup path")).unwrap();
        let runs = fs::canonicalize(self.db_path.parent().unwrap())
            .unwrap()
            .join(".br_recovery/schema-migrations");
        assert!(backup.starts_with(&runs), "{}", backup.display());
        let retained = fs::read_dir(&backup)
            .unwrap()
            .map(|entry| fs::read(entry.unwrap().path()).unwrap())
            .collect::<Vec<_>>();
        assert!(
            retained.contains(&self.db),
            "recovery bundle omitted the exact source database"
        );
        if let Some(wal) = &self.wal {
            assert!(
                retained.contains(wal),
                "recovery bundle omitted the exact source WAL"
            );
        }
    }
}

fn assert_previews_reviewed_migration(preview: &Value) {
    assert_eq!(preview["from_version"], 4, "{preview}");
    assert_eq!(preview["to_version"], CURRENT_SCHEMA_VERSION, "{preview}");
    assert_eq!(preview["migration_eligible"], true, "{preview}");
    assert_eq!(preview["automatic_rebuild_allowed"], false, "{preview}");
    let action = preview["planned_action"].as_str().unwrap();
    assert!(
        action.starts_with("reviewed in-place migration 4 -> "),
        "{action}"
    );
}

fn assert_recoverable_records_still_active(db_path: &Path) {
    let scratch = tempfile::tempdir().unwrap();
    let copy = scratch.path().join("copy.db");
    fs::copy(db_path, &copy).unwrap();
    let wal = PathBuf::from(format!("{}-wal", db_path.display()));
    if wal.exists() {
        fs::copy(wal, scratch.path().join("copy.db-wal")).unwrap();
    }
    let conn = Connection::open(copy.to_string_lossy().into_owned()).expect("open inspection copy");
    for (sql, expected) in [
        (
            "SELECT title FROM issues WHERE id = 'leg-u4i'",
            "Unflushed legacy issue",
        ),
        (
            "SELECT label FROM labels WHERE issue_id = 'leg-u4i'",
            "unflushed-label",
        ),
        (
            "SELECT text FROM comments WHERE issue_id = 'leg-u4i'",
            "unflushed comment",
        ),
        (
            "SELECT depends_on_id FROM dependencies WHERE issue_id = 'leg-u4i'",
            "leg-n57",
        ),
    ] {
        let rows = conn.query(sql).unwrap();
        assert_eq!(rows.len(), 1, "{sql}");
        assert_eq!(
            rows[0]
                .get(0)
                .and_then(beads_rust::franken_sync::SqliteValue::as_text),
            Some(expected)
        );
    }
    let dirty = conn
        .query("SELECT issue_id FROM dirty_issues WHERE issue_id = 'leg-u4i'")
        .expect("read dirty markers");
    assert_eq!(
        dirty.len(),
        1,
        "the original issue must remain exportable by its owning release"
    );
    let events = conn.query("SELECT count(*) FROM events").unwrap();
    assert_eq!(
        events[0]
            .get(0)
            .and_then(beads_rust::franken_sync::SqliteValue::as_integer),
        Some(7)
    );
    conn.close().expect("close inspection copy");
}

#[test]
fn discard_for_orphans_cannot_remove_unflushed_edits_or_audit_records() {
    // The flag never removes records, with or without orphans: the reviewed
    // migration keeps the orphan label along with everything else.
    for orphan in [false, true] {
        let workspace = BrWorkspace::new();
        let db_path = install_fixture(&workspace);
        seed_relations(&db_path, orphan, false);
        let source = Source::capture(&workspace);

        let preview = heal(&workspace, &["--discard-db-only", "--dry-run"], "preview");
        assert_previews_reviewed_migration(&preview);
        assert_eq!(preview["audit"]["db_only"].as_array().unwrap().len(), 2);
        if orphan {
            assert_eq!(
                preview["audit"]["orphan_relations"],
                serde_json::json!([{"table": "labels", "rows": 1}])
            );
        }
        source.assert_untouched("dry run must not migrate");

        let outcome = heal(&workspace, &["--discard-db-only"], "heal");
        source.assert_migrated_without_loss(&outcome);
        assert_recoverable_records_still_active(&db_path);
        if orphan {
            let orphans = query_copy(
                &db_path,
                "SELECT label FROM labels WHERE issue_id = 'leg-missing'",
            );
            assert_eq!(orphans.len(), 1);
            assert_eq!(orphans[0][0].as_text(), Some("orphan"));
        }
    }
}

#[test]
fn discard_unreadable_payload_cannot_omit_a_different_recoverable_issue() {
    let workspace = BrWorkspace::new();
    let db_path = install_fixture(&workspace);
    seed_relations(&db_path, true, true);
    let source = Source::capture(&workspace);

    let preview = heal(&workspace, &["--discard-db-only", "--dry-run"], "preview");
    assert_previews_reviewed_migration(&preview);
    assert!(
        preview["audit"]["db_only"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["id"] == "leg-n57" && issue["reason"] == "unreadable"),
        "{preview}"
    );
    source.assert_untouched("dry run must not migrate");

    // The upgrade moves raw rows: the payload the legacy decoder cannot read
    // is kept verbatim, not decoded, repaired or dropped.
    let outcome = heal(&workspace, &[], "heal");
    source.assert_migrated_without_loss(&outcome);
    assert_recoverable_records_still_active(&db_path);
    let unreadable = query_copy(
        &db_path,
        "SELECT updated_at FROM issues WHERE id = 'leg-n57'",
    );
    assert_eq!(unreadable[0][0].as_text(), Some("not a timestamp"));

    // Once upgraded there is nothing to heal, and the flag removes nothing.
    let again = heal(&workspace, &["--discard-db-only"], "heal_again");
    assert_eq!(again["heal_needed"], false, "{again}");
    assert_eq!(
        cells(&db_path, &source.queries),
        source.cells,
        "a later --discard-db-only heal changed original records"
    );
    assert_eq!(fs::read(&source.jsonl_path).unwrap(), source.jsonl);
    assert_recoverable_records_still_active(&db_path);
}

#[test]
fn discard_preservation_does_not_overwrite_a_superseding_jsonl_edit() {
    let workspace = BrWorkspace::new();
    let db_path = install_fixture(&workspace);
    seed_relations(&db_path, false, false);
    let jsonl_path = workspace.root.join(".beads/issues.jsonl");
    let exported = fs::read_to_string(&jsonl_path).expect("original JSONL");
    let rewritten: Vec<String> = exported
        .lines()
        .map(|line| {
            let mut row = json(line);
            if row["id"] == "leg-n57" {
                row["title"] = serde_json::json!("Newer upstream edit");
                row["updated_at"] = serde_json::json!("2999-01-01T00:00:00Z");
            }
            row.to_string()
        })
        .collect();
    fs::write(&jsonl_path, format!("{}\n", rewritten.join("\n"))).expect("newer export");
    let source = Source::capture(&workspace);

    // Neither store overwrites the other: the newer JSONL edit stays in
    // issues.jsonl and the database keeps its own leg-n57 row.
    let outcome = heal(&workspace, &["--discard-db-only"], "heal");
    source.assert_migrated_without_loss(&outcome);
    assert_recoverable_records_still_active(&db_path);
}
