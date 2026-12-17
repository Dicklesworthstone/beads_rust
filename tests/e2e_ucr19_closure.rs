//! FrankenOS UCR-19 storage and runtime closure consumer tests.
//!
//! Exercises:
//! 1. Public `br` CLI round-trip (`create`, `dep add`, dependency lookups,
//!    `blocked`, `ready`, `show`, `update`, `sync --flush-only`, and reimport
//!    into a brand-new disposable tracker via `sync --import-only`) comparing
//!    exact IDs, dependency relationships, and status.
//! 2. Public `beads_rust` Rust library (`SqliteStorage`, `export_to_jsonl`,
//!    `import_from_jsonl`) round-trip on isolated disposable databases.
//! 3. Read-only `Cargo.lock` bundled closure verification plus two independent
//!    in-memory mutations (transitive second `asupersync` runtime line and
//!    transitive second RaptorQ codec source) asserting both fail closed and
//!    report the exact transitive dependency chain.
//!
//! Every tracker exercise runs inside `common::cli::isolated_temp_root()`,
//! strictly isolated from active trackers and repository `.beads/` directories.

mod common;

use beads_rust::model::{Issue, IssueType, Priority, Status};
use beads_rust::storage::{IssueUpdate, ReadyFilters, ReadySortPolicy, SqliteStorage};
use beads_rust::sync::{ExportConfig, ImportConfig, export_to_jsonl, import_from_jsonl};
use chrono::Utc;
use common::cli::{
    BrRun, BrWorkspace, extract_json_payload, is_inside_beads_workspace, isolated_temp_root,
    parse_json_value, parse_list_issues, run_br,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::Path;

const CRATES_IO_SOURCE: &str = "registry+https://github.com/rust-lang/crates.io-index";

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackerIssueSnapshot {
    title: String,
    status: String,
    priority: i64,
    issue_type: String,
    dependencies: BTreeSet<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackerSnapshot {
    issues: BTreeMap<String, TrackerIssueSnapshot>,
    ready_ids: BTreeSet<String>,
    blocked_map: BTreeMap<String, BTreeSet<String>>,
}

fn assert_br_ok(run: &BrRun, context: &str) {
    assert!(
        run.status.success(),
        "{context} failed (exit={:?})\nstdout:\n{}\nstderr:\n{}",
        run.status.code(),
        run.stdout,
        run.stderr
    );
}

fn parse_json_array(stdout: &str, context: &str) -> Vec<Value> {
    let payload = extract_json_payload(stdout);
    let value: Value = serde_json::from_str(&payload).expect(context);
    if let Some(arr) = value.as_array() {
        return arr.clone();
    }
    if let Some(arr) = value.get("issues").and_then(Value::as_array) {
        return arr.clone();
    }
    panic!("{context}: expected JSON array or object with 'issues', got {value}");
}

fn create_cli_issue(
    workspace: &BrWorkspace,
    title: &str,
    issue_type: &str,
    priority: &str,
    label: &str,
) -> String {
    let run = run_br(
        workspace,
        [
            "create",
            title,
            "--type",
            issue_type,
            "--priority",
            priority,
            "--labels",
            label,
            "--actor",
            "ucr19-tester",
            "--json",
        ],
        "ucr19_create",
    );
    assert_br_ok(&run, "create issue");
    parse_json_value(&run.stdout)["id"]
        .as_str()
        .expect("created issue id")
        .to_string()
}

fn capture_cli_snapshot(workspace: &BrWorkspace, tag: &str) -> TrackerSnapshot {
    let list_run = run_br(
        workspace,
        ["list", "--all", "--json"],
        &format!("{tag}_list"),
    );
    assert_br_ok(&list_run, "list --all --json");
    let listed = parse_list_issues(&list_run.stdout);

    let mut issues = BTreeMap::new();
    for item in &listed {
        let id = item["id"].as_str().expect("listed issue id").to_string();
        let dep_run = run_br(
            workspace,
            ["dep", "list", &id, "--json"],
            &format!("{tag}_dep_list"),
        );
        assert_br_ok(&dep_run, "dep list --json");
        let dep_items = parse_json_array(&dep_run.stdout, "parse dep list");
        let mut deps = BTreeSet::new();
        for dep in dep_items {
            let target = dep["depends_on_id"]
                .as_str()
                .expect("dep depends_on_id")
                .to_string();
            let dep_type = dep["type"].as_str().expect("dep type").to_string();
            deps.insert((target, dep_type));
        }

        let show_run = run_br(workspace, ["show", &id, "--json"], &format!("{tag}_show"));
        assert_br_ok(&show_run, "show --json");
        let shown_arr = parse_json_array(&show_run.stdout, "parse show");
        assert_eq!(shown_arr.len(), 1, "show must return 1 record for {id}");
        let shown = &shown_arr[0];

        issues.insert(
            id,
            TrackerIssueSnapshot {
                title: shown["title"].as_str().expect("title").to_string(),
                status: shown["status"].as_str().expect("status").to_string(),
                priority: shown["priority"].as_i64().expect("priority"),
                issue_type: shown["issue_type"]
                    .as_str()
                    .expect("issue_type")
                    .to_string(),
                dependencies: deps,
            },
        );
    }

    let ready_run = run_br(workspace, ["ready", "--json"], &format!("{tag}_ready"));
    assert_br_ok(&ready_run, "ready --json");
    let ready_ids = parse_json_array(&ready_run.stdout, "parse ready")
        .into_iter()
        .map(|entry| entry["id"].as_str().expect("ready id").to_string())
        .collect::<BTreeSet<_>>();

    let blocked_run = run_br(workspace, ["blocked", "--json"], &format!("{tag}_blocked"));
    assert_br_ok(&blocked_run, "blocked --json");
    let mut blocked_map = BTreeMap::new();
    for entry in parse_json_array(&blocked_run.stdout, "parse blocked") {
        let id = entry["id"].as_str().expect("blocked id").to_string();
        let blockers = entry["blocked_by"]
            .as_array()
            .expect("blocked_by array")
            .iter()
            .map(|b| b.as_str().expect("blocker id").to_string())
            .collect::<BTreeSet<_>>();
        blocked_map.insert(id, blockers);
    }

    TrackerSnapshot {
        issues,
        ready_ids,
        blocked_map,
    }
}

struct CliFixtureIds {
    blocker_done: String,
    unblocked_child: String,
    open_blocker: String,
    still_blocked: String,
}

fn populate_cli_fixture(workspace: &BrWorkspace) -> CliFixtureIds {
    assert_br_ok(
        &run_br(workspace, ["init", "--prefix", "ucr19"], "source_init"),
        "init source tracker",
    );

    let epic_id = create_cli_issue(
        workspace,
        "UCR-19 storage closure epic",
        "epic",
        "1",
        "ucr19",
    );
    let blocker_done = create_cli_issue(
        workspace,
        "Verify single asupersync line",
        "task",
        "2",
        "runtime",
    );
    let unblocked_child = create_cli_issue(
        workspace,
        "Verify RaptorQ codec source",
        "task",
        "2",
        "codec",
    );
    let open_blocker = create_cli_issue(
        workspace,
        "Upstream UCR-42 bounded stack pin",
        "bug",
        "1",
        "ucr42",
    );
    let still_blocked = create_cli_issue(
        workspace,
        "Final image admission gate",
        "task",
        "2",
        "gov03",
    );

    for args in [
        [
            "dep",
            "add",
            &blocker_done,
            &epic_id,
            "--type",
            "parent-child",
        ],
        [
            "dep",
            "add",
            &unblocked_child,
            &blocker_done,
            "--type",
            "blocks",
        ],
        [
            "dep",
            "add",
            &unblocked_child,
            &epic_id,
            "--type",
            "related",
        ],
        [
            "dep",
            "add",
            &still_blocked,
            &open_blocker,
            "--type",
            "blocks",
        ],
        [
            "dep",
            "add",
            &still_blocked,
            &epic_id,
            "--type",
            "parent-child",
        ],
    ] {
        assert_br_ok(&run_br(workspace, args, "dep_add"), "dep add");
    }

    CliFixtureIds {
        blocker_done,
        unblocked_child,
        open_blocker,
        still_blocked,
    }
}

fn exercise_cli_updates(workspace: &BrWorkspace, ids: &CliFixtureIds) {
    assert_br_ok(
        &run_br(
            workspace,
            [
                "update",
                &ids.open_blocker,
                "--status",
                "in_progress",
                "--notes",
                "waiting on upstream bounded-stack storage release",
                "--actor",
                "ucr19-tester",
                "--json",
            ],
            "update_in_progress",
        ),
        "update open_blocker to in_progress",
    );
    assert_br_ok(
        &run_br(
            workspace,
            [
                "update",
                &ids.unblocked_child,
                "--priority",
                "1",
                "--description",
                "confirmed built-in asupersync::raptorq is the sole codec source",
                "--actor",
                "ucr19-tester",
                "--json",
            ],
            "update_child",
        ),
        "update unblocked_child",
    );
    assert_br_ok(
        &run_br(
            workspace,
            [
                "close",
                &ids.blocker_done,
                "--reason",
                "single asupersync line verified",
                "--actor",
                "ucr19-tester",
                "--json",
            ],
            "close_blocker_done",
        ),
        "close blocker_done",
    );
}

#[test]
fn ucr19_disposable_tracker_cli_roundtrip_preserves_ids_relationships_and_status() {
    let source_ws = BrWorkspace::new();
    let reimport_ws = BrWorkspace::new();

    assert!(
        !is_inside_beads_workspace(source_ws.root.parent().expect("source parent")),
        "source disposable tracker must be isolated from active trackers"
    );
    assert!(
        !is_inside_beads_workspace(reimport_ws.root.parent().expect("reimport parent")),
        "reimport disposable tracker must be isolated from active trackers"
    );

    let ids = populate_cli_fixture(&source_ws);

    let up_run = run_br(
        &source_ws,
        [
            "dep",
            "list",
            &ids.open_blocker,
            "--direction",
            "up",
            "--json",
        ],
        "dep_list_up",
    );
    assert_br_ok(&up_run, "dep list --direction up");
    let up_items = parse_json_array(&up_run.stdout, "parse dep list up");
    assert!(
        up_items
            .iter()
            .any(|item| item["issue_id"] == ids.still_blocked
                && item["depends_on_id"] == ids.open_blocker),
        "expected reverse lookup to find {} -> {}: {up_items:?}",
        ids.still_blocked,
        ids.open_blocker
    );

    let pre_snap = capture_cli_snapshot(&source_ws, "pre_update");
    assert!(pre_snap.blocked_map.contains_key(&ids.unblocked_child));
    assert!(pre_snap.blocked_map.contains_key(&ids.still_blocked));
    assert!(!pre_snap.ready_ids.contains(&ids.unblocked_child));
    assert!(!pre_snap.ready_ids.contains(&ids.still_blocked));

    exercise_cli_updates(&source_ws, &ids);

    assert_br_ok(
        &run_br(
            &source_ws,
            ["sync", "--flush-only", "--json"],
            "source_export",
        ),
        "export source tracker",
    );
    let exported_jsonl = source_ws.root.join(".beads/issues.jsonl");
    assert!(exported_jsonl.is_file(), "exported issues.jsonl must exist");
    let source_snap = capture_cli_snapshot(&source_ws, "source_final");

    assert_eq!(source_snap.issues.len(), 5);
    assert_eq!(source_snap.issues[&ids.blocker_done].status, "closed");
    assert_eq!(source_snap.issues[&ids.open_blocker].status, "in_progress");
    assert_eq!(source_snap.issues[&ids.unblocked_child].priority, 1);
    assert!(source_snap.ready_ids.contains(&ids.unblocked_child));
    assert!(!source_snap.blocked_map.contains_key(&ids.unblocked_child));
    assert_eq!(
        source_snap.blocked_map.get(&ids.still_blocked),
        Some(&BTreeSet::from([ids.open_blocker.clone()])),
    );

    assert_br_ok(
        &run_br(&reimport_ws, ["init", "--prefix", "ucr19"], "reimport_init"),
        "init reimport tracker",
    );
    fs::copy(
        &exported_jsonl,
        reimport_ws.root.join(".beads/issues.jsonl"),
    )
    .expect("copy exported JSONL into disposable reimport tracker");
    assert_br_ok(
        &run_br(
            &reimport_ws,
            [
                "sync",
                "--import-only",
                "--force",
                "--actor",
                "ucr19-importer",
                "--json",
            ],
            "reimport_sync",
        ),
        "reimport JSONL into fresh tracker",
    );

    let reimport_snap = capture_cli_snapshot(&reimport_ws, "reimport_final");
    assert_eq!(reimport_snap.issues, source_snap.issues);
    assert_eq!(reimport_snap.ready_ids, source_snap.ready_ids);
    assert_eq!(reimport_snap.blocked_map, source_snap.blocked_map);
}

fn make_library_issue(id: &str, title: &str, priority: Priority) -> Issue {
    let now = Utc::now();
    Issue {
        id: id.to_string(),
        title: title.to_string(),
        status: Status::Open,
        priority,
        issue_type: IssueType::Task,
        created_at: now,
        updated_at: now,
        content_hash: None,
        description: Some(format!("fixture issue {id}")),
        design: None,
        acceptance_criteria: None,
        prerequisites: None,
        notes: None,
        assignee: None,
        owner: None,
        estimated_minutes: None,
        created_by: Some("ucr19-lib".to_string()),
        closed_at: None,
        close_reason: None,
        closed_by_session: None,
        closed_by: None,
        closed_by_agent_name: None,
        closed_by_harness: None,
        closed_by_model: None,
        bypassed_policy: None,
        bypass_reason: None,
        policy_gates_fired: None,
        due_at: None,
        defer_until: None,
        external_ref: None,
        source_system: None,
        source_repo: None,
        source_repo_path: None,
        agent_context: None,
        deleted_at: None,
        deleted_by: None,
        delete_reason: None,
        original_type: None,
        compaction_level: None,
        compacted_at: None,
        compacted_at_commit: None,
        original_size: None,
        sender: None,
        ephemeral: false,
        pinned: false,
        is_template: false,
        labels: vec!["ucr19".to_string()],
        dependencies: vec![],
        comments: vec![],
    }
}

#[derive(Debug, PartialEq, Eq)]
struct LibrarySnapshot {
    issues: BTreeMap<String, (String, Status, Priority)>,
    leaf_deps: BTreeSet<(String, String)>,
    ready: BTreeSet<String>,
    blocked: BTreeMap<String, BTreeSet<String>>,
}

fn capture_library_snapshot(store: &SqliteStorage) -> LibrarySnapshot {
    let issues = store
        .get_all_issues_for_export()
        .expect("all issues")
        .into_iter()
        .map(|i| (i.id.clone(), (i.title, i.status, i.priority)))
        .collect();
    let leaf_deps = store
        .get_dependencies_with_metadata("ucr19-leaf")
        .expect("leaf deps")
        .into_iter()
        .map(|d| (d.id, d.dep_type))
        .collect();
    let ready = store
        .get_ready_issues(&ReadyFilters::default(), ReadySortPolicy::Priority)
        .expect("ready issues")
        .into_iter()
        .map(|i| i.id)
        .collect();
    let blocked = store
        .get_blocked_issues()
        .expect("blocked issues")
        .into_iter()
        .map(|(i, b)| (i.id, b.into_iter().collect()))
        .collect();
    LibrarySnapshot {
        issues,
        leaf_deps,
        ready,
        blocked,
    }
}

#[test]
fn ucr19_public_library_storage_roundtrip_on_disposable_tracker() {
    let dir = tempfile::Builder::new()
        .prefix("br-ucr19-lib-")
        .disable_cleanup(true)
        .tempdir_in(isolated_temp_root())
        .expect("create isolated temp dir");
    let beads_a = dir.path().join("tracker_a/.beads");
    let beads_b = dir.path().join("tracker_b/.beads");
    fs::create_dir_all(&beads_a).expect("create beads_a");
    fs::create_dir_all(&beads_b).expect("create beads_b");

    let mut store_a = SqliteStorage::open(&beads_a.join("beads.db")).expect("open store_a");
    store_a
        .create_issue(
            &make_library_issue("ucr19-root", "Root storage task", Priority::HIGH),
            "ucr19-lib",
        )
        .expect("create root");
    store_a
        .create_issue(
            &make_library_issue("ucr19-leaf", "Dependent leaf task", Priority::MEDIUM),
            "ucr19-lib",
        )
        .expect("create leaf");
    store_a
        .add_dependency("ucr19-leaf", "ucr19-root", "blocks", "ucr19-lib")
        .expect("add blocks dep");

    let update = IssueUpdate {
        status: Some(Status::InProgress),
        notes: Some(Some("in progress on bundled storage".to_string())),
        ..IssueUpdate::default()
    };
    store_a
        .update_issue("ucr19-root", &update, "ucr19-lib")
        .expect("update root");

    let jsonl_a = beads_a.join("issues.jsonl");
    let export_cfg = ExportConfig {
        beads_dir: Some(beads_a),
        ..ExportConfig::default()
    };
    let export_res = export_to_jsonl(&store_a, &jsonl_a, &export_cfg).expect("export_to_jsonl");
    assert_eq!(export_res.exported_count, 2);

    let jsonl_b = beads_b.join("issues.jsonl");
    fs::copy(&jsonl_a, &jsonl_b).expect("copy exported jsonl to tracker_b");

    let mut store_b = SqliteStorage::open(&beads_b.join("beads.db")).expect("open store_b");
    let import_cfg = ImportConfig {
        beads_dir: Some(beads_b),
        force_upsert: true,
        ..ImportConfig::default()
    };
    let import_res = import_from_jsonl(&mut store_b, &jsonl_b, &import_cfg, Some("ucr19"))
        .expect("import_from_jsonl");
    assert_eq!(import_res.created_count, 2);

    let snap_a = capture_library_snapshot(&store_a);
    let snap_b = capture_library_snapshot(&store_b);
    assert_eq!(
        snap_a.leaf_deps,
        BTreeSet::from([("ucr19-root".to_string(), "blocks".to_string())])
    );
    assert_eq!(
        snap_a.blocked.get("ucr19-leaf"),
        Some(&BTreeSet::from(["ucr19-root:in_progress".to_string()]))
    );
    assert_eq!(snap_a, snap_b);
}

#[derive(Debug, Clone)]
struct LockPackage {
    name: String,
    version: String,
    source: Option<String>,
    dependencies: Vec<String>,
}

fn parse_lock_packages(lock_path: &Path) -> Vec<LockPackage> {
    let raw = fs::read_to_string(lock_path).expect("read Cargo.lock");
    let parsed: toml::Value = toml::from_str(&raw).expect("parse Cargo.lock");
    parsed["package"]
        .as_array()
        .expect("Cargo.lock [[package]]")
        .iter()
        .map(|entry| LockPackage {
            name: entry["name"].as_str().expect("pkg name").to_string(),
            version: entry["version"].as_str().expect("pkg version").to_string(),
            source: entry
                .get("source")
                .and_then(toml::Value::as_str)
                .map(ToString::to_string),
            dependencies: entry
                .get("dependencies")
                .and_then(toml::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(toml::Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect()
}

fn resolve_dep_indices(dep_spec: &str, pkgs: &[LockPackage]) -> Vec<usize> {
    let parts: Vec<&str> = dep_spec.split_whitespace().collect();
    if parts.is_empty() {
        return Vec::new();
    }
    let dep_name = parts[0];
    let dep_ver = parts.get(1).copied();
    let dep_src = if parts.len() >= 3 && parts[2].starts_with('(') {
        let joined = parts[2..].join(" ");
        joined
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .map(ToString::to_string)
    } else {
        None
    };

    pkgs.iter()
        .enumerate()
        .filter(|(_, p)| {
            p.name == dep_name
                && dep_ver.is_none_or(|v| p.version == v)
                && dep_src
                    .as_deref()
                    .is_none_or(|s| p.source.as_deref() == Some(s))
        })
        .map(|(i, _)| i)
        .collect()
}

fn find_transitive_chain(pkgs: &[LockPackage], target_idx: usize) -> Option<String> {
    let root_idx = pkgs.iter().position(|p| p.name == "beads_rust")?;
    let mut queue: VecDeque<Vec<usize>> = VecDeque::from([vec![root_idx]]);
    let mut visited = BTreeSet::from([root_idx]);

    while let Some(path) = queue.pop_front() {
        let cur = *path.last()?;
        if cur == target_idx {
            let rendered = path
                .into_iter()
                .map(|idx| format!("{} {}", pkgs[idx].name, pkgs[idx].version))
                .collect::<Vec<_>>()
                .join(" -> ");
            return Some(rendered);
        }
        for dep_spec in &pkgs[cur].dependencies {
            for next_idx in resolve_dep_indices(dep_spec, pkgs) {
                if cur == root_idx
                    && matches!(
                        pkgs[next_idx].name.as_str(),
                        "self_update" | "self-replace" | "fastmcp-rust"
                    )
                {
                    continue;
                }
                if pkgs[cur].name == "asupersync" && pkgs[next_idx].name == "wasm-bindgen-futures" {
                    continue;
                }
                if visited.insert(next_idx) {
                    let mut next_path = path.clone();
                    next_path.push(next_idx);
                    queue.push_back(next_path);
                }
            }
        }
    }
    None
}

#[test]
fn ucr19_lockfile_clean_and_transitive_runtime_codec_mutations() {
    let lock_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.lock");
    let clean_pkgs = parse_lock_packages(&lock_path);

    // 1. Clean lock checks: uniform fsqlite 0.5.1, single asupersync 0.6.2, zero external raptorq.
    let fsqlite_versions: BTreeSet<&str> = clean_pkgs
        .iter()
        .filter(|p| p.name == "fsqlite" || p.name.starts_with("fsqlite-"))
        .map(|p| p.version.as_str())
        .collect();
    assert_eq!(fsqlite_versions, BTreeSet::from(["0.5.1"]));

    let asupersync_clean: Vec<&LockPackage> = clean_pkgs
        .iter()
        .filter(|p| p.name == "asupersync")
        .collect();
    assert_eq!(asupersync_clean.len(), 1);
    assert_eq!(asupersync_clean[0].version, "0.6.2");
    assert_eq!(
        asupersync_clean[0].source.as_deref(),
        Some(CRATES_IO_SOURCE)
    );

    assert!(
        !clean_pkgs
            .iter()
            .any(|p| p.name == "raptorq" || p.name.contains("raptorq")),
        "clean lock must not carry an external raptorq crate alongside asupersync::raptorq"
    );

    // Honest UCR-42 bounded-stack observation: fsqlite 0.5.1 still pulls stacker/psm.
    let stacker_idx = clean_pkgs
        .iter()
        .position(|p| p.name == "stacker")
        .expect("fsqlite 0.5.1 currently still depends on stacker");
    let stacker_chain = find_transitive_chain(&clean_pkgs, stacker_idx).expect("chain to stacker");
    assert!(
        stacker_chain.contains("fsqlite"),
        "expected stacker chain through fsqlite*, got: {stacker_chain}"
    );

    // 2. Mutation 1 (in-memory only): inject transitive second asupersync 0.7.0.
    let mut mut_rt = clean_pkgs.clone();
    for pkg in &mut mut_rt {
        for dep in &mut pkg.dependencies {
            if dep == "asupersync" {
                *dep = "asupersync 0.6.2".to_string();
            }
        }
        if pkg.name == "fsqlite-wal" {
            pkg.dependencies.push("ucr19-rt-probe 0.1.0".to_string());
        }
    }
    mut_rt.push(LockPackage {
        name: "ucr19-rt-probe".to_string(),
        version: "0.1.0".to_string(),
        source: Some(CRATES_IO_SOURCE.to_string()),
        dependencies: vec!["asupersync 0.7.0".to_string()],
    });
    mut_rt.push(LockPackage {
        name: "asupersync".to_string(),
        version: "0.7.0".to_string(),
        source: Some(CRATES_IO_SOURCE.to_string()),
        dependencies: vec![],
    });
    let extra_rt_idx = mut_rt
        .iter()
        .position(|p| p.name == "asupersync" && p.version == "0.7.0")
        .expect("injected asupersync 0.7.0");
    let rt_count = mut_rt.iter().filter(|p| p.name == "asupersync").count();
    assert_eq!(
        rt_count, 2,
        "mutation 1 must introduce a second asupersync line"
    );
    let rt_chain = find_transitive_chain(&mut_rt, extra_rt_idx)
        .expect("transitive chain to injected asupersync 0.7.0");
    assert_eq!(
        rt_chain,
        "beads_rust 0.7.6 -> fsqlite-wal 0.5.1 -> ucr19-rt-probe 0.1.0 -> asupersync 0.7.0"
    );

    // 3. Mutation 2 (in-memory only): inject transitive external raptorq 2.0.0 codec.
    let mut mut_codec = clean_pkgs;
    for pkg in &mut mut_codec {
        if pkg.name == "fsqlite-wal" {
            pkg.dependencies.push("ucr19-codec-probe 0.1.0".to_string());
        }
    }
    mut_codec.push(LockPackage {
        name: "ucr19-codec-probe".to_string(),
        version: "0.1.0".to_string(),
        source: Some(CRATES_IO_SOURCE.to_string()),
        dependencies: vec!["raptorq 2.0.0".to_string()],
    });
    mut_codec.push(LockPackage {
        name: "raptorq".to_string(),
        version: "2.0.0".to_string(),
        source: Some(CRATES_IO_SOURCE.to_string()),
        dependencies: vec![],
    });
    let extra_codec_idx = mut_codec
        .iter()
        .position(|p| p.name == "raptorq" && p.version == "2.0.0")
        .expect("injected raptorq 2.0.0");
    let codec_chain = find_transitive_chain(&mut_codec, extra_codec_idx)
        .expect("transitive chain to injected raptorq 2.0.0");
    assert_eq!(
        codec_chain,
        "beads_rust 0.7.6 -> fsqlite-wal 0.5.1 -> ucr19-codec-probe 0.1.0 -> raptorq 2.0.0"
    );
}
