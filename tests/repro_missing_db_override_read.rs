//! A read whose explicit database path does not exist (GitHub #631).
//!
//! A typo in `--db` (or `BD_DB`) used to give the read a brand-new empty
//! database at the mistyped path, so it answered "Issue not found" or an
//! empty list with no hint that the path was wrong, and every later call with
//! the same path read the empty store without any error. A read must refuse a
//! missing database it was explicitly pointed at, report it as
//! `DATABASE_NOT_FOUND` (exit 2) naming the path, and create nothing at all:
//! no database, no WAL/SHM, no lock or namespace sidecars. `BD_DATABASE` and
//! `BEADS_DB` only steer workspace discovery, so a read under them is served
//! by the workspace's own database; it must still create nothing.

mod common;

use common::cli::{BrRun, BrWorkspace, parse_created_id, run_br, run_br_with_env};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Every file and directory under the workspace, relative to its root. The
/// harness's own `logs/` directory is excluded: it records each run.
fn workspace_entries(root: &Path) -> BTreeSet<PathBuf> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<PathBuf>) {
        for entry in fs::read_dir(dir).expect("read workspace dir") {
            let path = entry.expect("dir entry").path();
            let relative = path.strip_prefix(root).expect("relative").to_path_buf();
            if relative == Path::new("logs") {
                continue;
            }
            let is_dir = fs::symlink_metadata(&path).expect("metadata").is_dir();
            out.insert(relative);
            if is_dir {
                walk(root, &path, out);
            }
        }
    }
    let mut entries = BTreeSet::new();
    walk(root, root, &mut entries);
    entries
}

/// The spellings under which an error may name `path`: as given, and with its
/// parent directory resolved (startup canonicalizes the override's parent).
fn path_spellings(path: &Path) -> Vec<String> {
    let mut spellings = vec![path.display().to_string()];
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = fs::canonicalize(parent)
    {
        spellings.push(parent.join(name).display().to_string());
    }
    spellings
}

/// An initialized workspace holding one real issue, so a misrouted read is
/// distinguishable from a genuinely absent issue.
fn workspace_with_issue() -> (BrWorkspace, String) {
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init", "--prefix", "t", "-q"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);
    let create = run_br(&workspace, ["create", "Seed issue", "-q"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let list = run_br(&workspace, ["list", "--json"], "list-real");
    assert!(list.status.success(), "list failed: {}", list.stderr);
    let id = common::cli::extract_issues_array(&list.stdout)
        .first()
        .and_then(|issue| issue.get("id"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| parse_created_id(&create.stdout));
    assert!(!id.is_empty(), "could not determine the seeded issue id");
    (workspace, id)
}

/// A named way to misspell the database path, given the workspace root.
type MissingPathShape = (&'static str, fn(&Path) -> PathBuf);

/// The per-invocation settings that can carry a database path.
#[derive(Clone, Copy, Debug)]
enum Route {
    /// `--db <path>` on the command line.
    CliFlag,
    /// `BD_DB=<path>` in the environment.
    BdDbEnv,
    /// `BD_DATABASE=<path>` in the environment.
    BdDatabaseEnv,
    /// `BEADS_DB=<path>` in the environment.
    BeadsDbEnv,
}

impl Route {
    /// Whether the route chooses the database file itself. `BD_DATABASE` and
    /// `BEADS_DB` only steer workspace discovery: the file inside the
    /// workspace still comes from `metadata.json`.
    const fn names_database_file(self) -> bool {
        matches!(self, Self::CliFlag | Self::BdDbEnv)
    }
}

fn run_with_missing_db(
    workspace: &BrWorkspace,
    route: Route,
    missing_db: &Path,
    command: &[&str],
    label: &str,
) -> BrRun {
    let db = missing_db.to_str().expect("utf-8 path");
    let env_key = match route {
        Route::CliFlag => {
            let mut args = vec!["--json", "--db", db];
            args.extend_from_slice(command);
            return run_br(workspace, args, label);
        }
        Route::BdDbEnv => "BD_DB",
        Route::BdDatabaseEnv => "BD_DATABASE",
        Route::BeadsDbEnv => "BEADS_DB",
    };
    let mut args = vec!["--json"];
    args.extend_from_slice(command);
    run_br_with_env(workspace, args, [(env_key, db)], label)
}

#[test]
fn read_with_missing_explicit_database_refuses_and_creates_nothing() {
    let mut failures = Vec::new();
    // `<root>/beads.db` is the reported typo (the `/.beads` segment dropped);
    // `.beads/typo.db` takes the in-workspace resolution branch instead.
    let shapes: [MissingPathShape; 2] = [
        ("dropped-dot-beads", |root| root.join("beads.db")),
        ("inside-dot-beads", |root| {
            root.join(".beads").join("typo.db")
        }),
    ];
    for (shape, missing_for) in shapes {
        for route in [
            Route::CliFlag,
            Route::BdDbEnv,
            Route::BdDatabaseEnv,
            Route::BeadsDbEnv,
        ] {
            let (workspace, id) = workspace_with_issue();
            let real_db = workspace.root.join(".beads").join("beads.db");
            let real_db_bytes = fs::read(&real_db).expect("read real database");
            let missing_db = missing_for(&workspace.root);
            let spellings = path_spellings(&missing_db);
            // Reads of issue data: refused when the route names the missing
            // file, served by the workspace database otherwise.
            let reads: Vec<Vec<&str>> = vec![
                vec!["show", id.as_str()],
                vec!["list"],
                vec!["ready"],
                vec!["blocked"],
                vec!["count"],
                vec!["search", "Seed"],
                vec!["stats"],
                vec!["stale"],
                vec!["sync", "--status"],
            ];
            // `info` is a path diagnostic: it reports the configured database
            // path without reading issues, so it is only held to creating
            // nothing.
            let diagnostics: Vec<Vec<&str>> = vec![vec!["info"]];
            let cases = reads
                .into_iter()
                .map(|command| (command, true))
                .chain(diagnostics.into_iter().map(|command| (command, false)));
            for (command, reads_issues) in cases {
                let before = workspace_entries(&workspace.root);
                let label = format!("{shape}-{route:?}-{}", command.join("-"));
                let run = run_with_missing_db(&workspace, route, &missing_db, &command, &label);
                let after = workspace_entries(&workspace.root);
                let created: Vec<_> = after.difference(&before).collect();
                let output = format!("{}{}", run.stdout, run.stderr);
                let case = format!("[{shape} {route:?} br {}]", command.join(" "));
                if reads_issues && !route.names_database_file() {
                    // Served by the workspace's own database, as before.
                    if !run.status.success() {
                        failures.push(format!(
                            "{case} exit {:?}, expected the workspace database to serve the read: {}",
                            run.status.code(),
                            output.trim()
                        ));
                    }
                } else if reads_issues {
                    if run.status.code() != Some(2) {
                        failures.push(format!(
                            "{case} exit {:?}, expected 2: {}",
                            run.status.code(),
                            output.trim()
                        ));
                    }
                    if !output.contains("DATABASE_NOT_FOUND") {
                        failures.push(format!("{case} did not report DATABASE_NOT_FOUND"));
                    }
                    if !spellings.iter().any(|spelling| output.contains(spelling)) {
                        failures.push(format!("{case} did not name the missing path"));
                    }
                }
                if !created.is_empty() {
                    failures.push(format!("{case} created {created:?}"));
                }
                if missing_db.exists() {
                    failures.push(format!("{case} left a database at the missing path"));
                }
            }
            assert_eq!(
                fs::read(&real_db).expect("re-read real database"),
                real_db_bytes,
                "reads through a missing override must not touch the real database"
            );
        }
    }
    assert!(
        failures.is_empty(),
        "{} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The refusal is specific to a missing file. An existing explicit database
/// is still read normally, and `--no-db` still reads the JSONL without one.
#[test]
fn read_with_existing_explicit_database_and_no_db_view_still_work() {
    let (workspace, id) = workspace_with_issue();
    let real_db = workspace.root.join(".beads").join("beads.db");
    let shown = run_br(
        &workspace,
        [
            "--json",
            "--db",
            real_db.to_str().unwrap(),
            "show",
            id.as_str(),
        ],
        "show-explicit-existing",
    );
    assert!(
        shown.status.success(),
        "show through an existing --db failed: {}",
        shown.stderr
    );
    assert!(shown.stdout.contains("Seed issue"), "{}", shown.stdout);

    let missing_db = workspace.root.join("beads.db");
    let before = workspace_entries(&workspace.root);
    let no_db = run_br(
        &workspace,
        [
            "--json",
            "--no-db",
            "--db",
            missing_db.to_str().unwrap(),
            "list",
        ],
        "list-no-db-with-missing-override",
    );
    let after = workspace_entries(&workspace.root);
    eprintln!(
        "no-db with missing --db: exit {:?} stdout={} stderr={}",
        no_db.status.code(),
        no_db.stdout,
        no_db.stderr
    );
    assert!(
        after.difference(&before).next().is_none(),
        "--no-db with a missing --db created {:?}",
        after.difference(&before).collect::<Vec<_>>()
    );
}
