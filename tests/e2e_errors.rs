mod common;

use beads_rust::franken_sync::{Connection, SqliteValue};
use beads_rust::storage::SqliteStorage;
use common::cli::{BrWorkspace, extract_json_payload, run_br, run_br_with_env};
use serde_json::Value;
use std::fs;

fn parse_created_id(stdout: &str) -> String {
    let line = stdout.lines().next().unwrap_or("");
    // Handle both formats: "Created bd-xxx: title" and "✓ Created bd-xxx: title"
    let normalized = line.strip_prefix("✓ ").unwrap_or(line);
    let id_part = normalized
        .strip_prefix("Created ")
        .and_then(|rest| rest.split(':').next())
        .unwrap_or("");
    id_part.trim().to_string()
}

fn create_issue_with_description(
    workspace: &BrWorkspace,
    title: &str,
    issue_type: Option<&str>,
    description: Option<&str>,
    label: &str,
) -> String {
    let mut args = vec!["create".to_string(), title.to_string()];
    if let Some(kind) = issue_type {
        args.push("--type".to_string());
        args.push(kind.to_string());
    }
    if let Some(text) = description {
        args.push("--description".to_string());
        args.push(text.to_string());
    }
    let create = run_br(workspace, args, label);
    assert!(create.status.success(), "create failed: {}", create.stderr);
    parse_created_id(&create.stdout)
}

fn run_lint_json(workspace: &BrWorkspace, mut args: Vec<String>, label: &str) -> Value {
    args.push("--json".to_string());
    let lint = run_br(workspace, args, label);
    assert!(lint.status.success(), "lint json failed: {}", lint.stderr);
    let payload = extract_json_payload(&lint.stdout);
    serde_json::from_str(&payload).expect("parse lint json")
}

fn overwrite_local_tombstone_title(workspace: &BrWorkspace, id: &str, title: &str) {
    let db_path = workspace.root.join(".beads").join("beads.db");
    let storage = SqliteStorage::open(&db_path).expect("open local beads db");
    let mut issue = storage
        .get_issue(id)
        .expect("read issue from db")
        .expect("issue should exist in db");
    assert_eq!(
        issue.status.as_str(),
        "tombstone",
        "local override helper expects a tombstone issue"
    );
    issue.title = title.to_string();
    storage
        .upsert_issue_for_import(&issue)
        .expect("write divergent local tombstone");
}

fn assert_issue_title_and_clean_sync_state(
    workspace: &BrWorkspace,
    id: &str,
    expected_title: &str,
    show_label: &str,
    status_label: &str,
) {
    let show = run_br(workspace, ["show", id, "--json"], show_label);
    assert!(show.status.success(), "show failed: {}", show.stderr);
    let payload = extract_json_payload(&show.stdout);
    let json: Value = serde_json::from_str(&payload).expect("parse show json");
    let record = if json.is_array() {
        json.as_array().and_then(|rows| rows.first()).cloned()
    } else {
        Some(json.clone())
    }
    .expect("show should return a record");
    assert_eq!(record["status"].as_str(), Some("tombstone"));
    assert_eq!(record["title"].as_str(), Some(expected_title));

    let status = run_br(workspace, ["sync", "--status", "--json"], status_label);
    assert!(status.status.success(), "status failed: {}", status.stderr);
    let payload = extract_json_payload(&status.stdout);
    let json: Value = serde_json::from_str(&payload).expect("parse status json");
    assert_eq!(
        json["dirty_count"].as_u64(),
        Some(0),
        "import should not re-dirty tombstones that were already present in JSONL"
    );
}

#[test]
fn required_acceptance_checklist_refuses_a_close_without_checked_boxes() {
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "checklist_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);
    fs::write(
        workspace.root.join(".beads").join("policy.yaml"),
        "workflow:\n  required_fields:\n    closed: [acceptance_checklist_complete]\n",
    )
    .expect("write checklist policy");
    let create = |title: &str, criteria: &str| {
        let created = run_br(
            &workspace,
            ["create", title, "--acceptance-criteria", criteria],
            "checklist_create",
        );
        assert!(
            created.status.success(),
            "create failed: {}",
            created.stderr
        );
        parse_created_id(&created.stdout)
    };

    let prose = create("Prose only", "Retry keeps its ID");
    let refused = run_br(
        &workspace,
        ["close", &prose, "--json"],
        "checklist_prose_close",
    );
    assert_eq!(refused.status.code(), Some(4), "{}", refused.stderr);
    let json = parse_error_json(&refused.stdout).expect("structured policy error");
    assert_eq!(json["error"]["code"], "POLICY_VIOLATION");
    let violations = json["error"]["context"]["violations"]
        .as_array()
        .expect("violations");
    assert_eq!(violations.len(), 1);
    assert_eq!(
        violations[0]["gate"],
        "transition_acceptance_checklist_incomplete"
    );
    assert_eq!(violations[0]["detail"]["reason"], "no_checklist_items");

    let checked = create("Checked", "- [x] Retry keeps its ID");
    let closed = run_br(
        &workspace,
        ["close", &checked, "--json"],
        "checklist_checked_close",
    );
    assert!(closed.status.success(), "close failed: {}", closed.stderr);
}

#[test]
fn required_due_at_refuses_a_waiting_status_without_a_return_date() {
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "due_required_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);
    let issue = run_br(
        &workspace,
        ["create", "Waits on a vendor"],
        "due_required_create",
    );
    assert!(issue.status.success(), "create failed: {}", issue.stderr);
    let id = parse_created_id(&issue.stdout);
    let claim = run_br(
        &workspace,
        ["update", &id, "--status", "in_progress"],
        "due_required_claim",
    );
    assert!(claim.status.success(), "claim failed: {}", claim.stderr);
    fs::write(
        workspace.root.join(".beads").join("policy.yaml"),
        "workflow:\n  required_fields:\n    \"in_progress -> in_review\": [due_at]\n",
    )
    .expect("write due_at policy");

    let undated = run_br(
        &workspace,
        ["update", &id, "--status", "in_review", "--json"],
        "due_required_undated",
    );
    assert_eq!(undated.status.code(), Some(4), "{}", undated.stderr);
    let json = parse_error_json(&undated.stdout).expect("structured policy error");
    assert_eq!(json["error"]["code"], "POLICY_VIOLATION");
    let violations = json["error"]["context"]["violations"]
        .as_array()
        .expect("violations");
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0]["gate"], "transition_due_at_missing");
    assert_eq!(violations[0]["detail"]["required_field"], "due_at");

    let dated = run_br(
        &workspace,
        [
            "update",
            &id,
            "--status",
            "in_review",
            "--due",
            "+2d",
            "--json",
        ],
        "due_required_dated",
    );
    assert!(
        dated.status.success(),
        "dated update failed: {}",
        dated.stderr
    );
    let storage = SqliteStorage::open(&workspace.root.join(".beads").join("beads.db"))
        .expect("open storage after the dated transition");
    let moved = storage.get_issue(&id).unwrap().unwrap();
    assert_eq!(moved.status.as_str(), "in_review");
    assert!(moved.due_at.is_some());
}

#[test]
fn e2e_error_handling() {
    let _log = common::test_log("e2e_error_handling");
    let workspace = BrWorkspace::new();

    let list_uninit = run_br(&workspace, ["list"], "list_uninitialized");
    assert!(!list_uninit.status.success());

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(&workspace, ["create", "Bad status"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let id = parse_created_id(&create.stdout);

    let bad_priority = run_br(
        &workspace,
        ["list", "--priority-min", "9"],
        "list_bad_priority",
    );
    assert!(!bad_priority.status.success());

    let bad_ready_priority = run_br(
        &workspace,
        ["ready", "--priority", "9"],
        "ready_bad_priority",
    );
    assert!(!bad_ready_priority.status.success());

    let bad_label = run_br(
        &workspace,
        ["update", &id, "--add-label", "bad label"],
        "update_bad_label",
    );
    assert!(!bad_label.status.success());

    let show_missing = run_br(&workspace, ["show", "bd-doesnotexist"], "show_missing");
    assert!(!show_missing.status.success());

    let delete_missing = run_br(&workspace, ["delete", "bd-doesnotexist"], "delete_missing");
    assert!(!delete_missing.status.success());

    let beads_dir = workspace.root.join(".beads");
    let issues_path = beads_dir.join("issues.jsonl");
    fs::write(
        &issues_path,
        "<<<<<<< HEAD\n{}\n=======\n{}\n>>>>>>> branch\n",
    )
    .expect("write conflict jsonl");

    let sync_bad = run_br(&workspace, ["sync", "--import-only"], "sync_bad_jsonl");
    assert!(!sync_bad.status.success());
}

#[test]
fn e2e_sync_force_import_keeps_jsonl_authoritative_for_existing_tombstones() {
    let _log =
        common::test_log("e2e_sync_force_import_keeps_jsonl_authoritative_for_existing_tombstones");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(
        &workspace,
        ["create", "JSONL tombstone title", "--json"],
        "create",
    );
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let created: Value =
        serde_json::from_str(&extract_json_payload(&create.stdout)).expect("create json");
    let id = created["id"].as_str().expect("issue id").to_string();

    let flush_open = run_br(&workspace, ["sync", "--flush-only"], "flush_open");
    assert!(
        flush_open.status.success(),
        "flush open failed: {}",
        flush_open.stderr
    );

    let delete = run_br(
        &workspace,
        ["delete", &id, "--force", "--no-auto-flush"],
        "delete",
    );
    assert!(delete.status.success(), "delete failed: {}", delete.stderr);

    let flush_tombstone = run_br(&workspace, ["sync", "--flush-only"], "flush_tombstone");
    assert!(
        flush_tombstone.status.success(),
        "flush tombstone failed: {}",
        flush_tombstone.stderr
    );

    overwrite_local_tombstone_title(&workspace, &id, "stale local tombstone title");

    let import = run_br(
        &workspace,
        ["sync", "--import-only", "--force", "--json"],
        "force_import",
    );
    assert!(
        import.status.success(),
        "force import failed: {}",
        import.stderr
    );

    assert_issue_title_and_clean_sync_state(
        &workspace,
        &id,
        "JSONL tombstone title",
        "show_after_force_import",
        "status_after_force_import",
    );
}

#[test]
fn e2e_sync_rebuild_keeps_jsonl_authoritative_for_existing_tombstones() {
    let _log =
        common::test_log("e2e_sync_rebuild_keeps_jsonl_authoritative_for_existing_tombstones");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(
        &workspace,
        ["create", "JSONL tombstone title", "--json"],
        "create",
    );
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let created: Value =
        serde_json::from_str(&extract_json_payload(&create.stdout)).expect("create json");
    let id = created["id"].as_str().expect("issue id").to_string();

    let flush_open = run_br(&workspace, ["sync", "--flush-only"], "flush_open");
    assert!(
        flush_open.status.success(),
        "flush open failed: {}",
        flush_open.stderr
    );

    let delete = run_br(
        &workspace,
        ["delete", &id, "--force", "--no-auto-flush"],
        "delete",
    );
    assert!(delete.status.success(), "delete failed: {}", delete.stderr);

    let flush_tombstone = run_br(&workspace, ["sync", "--flush-only"], "flush_tombstone");
    assert!(
        flush_tombstone.status.success(),
        "flush tombstone failed: {}",
        flush_tombstone.stderr
    );

    overwrite_local_tombstone_title(&workspace, &id, "stale local tombstone title");

    let rebuild = run_br(
        &workspace,
        ["sync", "--import-only", "--rebuild", "--json"],
        "rebuild_import",
    );
    assert!(
        rebuild.status.success(),
        "rebuild import failed: {}",
        rebuild.stderr
    );

    assert_issue_title_and_clean_sync_state(
        &workspace,
        &id,
        "JSONL tombstone title",
        "show_after_rebuild_import",
        "status_after_rebuild_import",
    );
}

#[test]
fn e2e_update_tombstone_rejected() {
    let _log = common::test_log("e2e_update_tombstone_rejected");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(&workspace, ["create", "To delete", "--json"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let created: Value =
        serde_json::from_str(&extract_json_payload(&create.stdout)).expect("create json");
    let id = created["id"].as_str().expect("issue id");

    let delete = run_br(
        &workspace,
        [
            "delete",
            id,
            "--force",
            "--reason",
            "Delete for update regression",
        ],
        "delete",
    );
    assert!(delete.status.success(), "delete failed: {}", delete.stderr);

    let update = run_br(
        &workspace,
        ["update", id, "--status", "open", "--json"],
        "update_tombstone",
    );
    assert!(!update.status.success(), "tombstone update should fail");
    assert_eq!(update.status.code(), Some(4), "exit code should be 4");

    let json = parse_error_json(&update.stdout).expect("should be valid error json");
    assert!(verify_error_structure(&json), "missing required fields");
    assert_eq!(json["error"]["code"], "VALIDATION_FAILED");
    assert!(
        json["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("cannot update tombstone issue")),
        "error should explain that tombstones cannot be updated"
    );

    let show = run_br(&workspace, ["show", id, "--json"], "show_tombstone");
    assert!(show.status.success(), "show failed: {}", show.stderr);
    let show_json: Value =
        serde_json::from_str(&extract_json_payload(&show.stdout)).expect("show json");
    assert_eq!(show_json[0]["status"], "tombstone");
}

#[test]
fn e2e_update_invalid_parent_does_not_partially_apply_other_changes() {
    let _log = common::test_log("e2e_update_invalid_parent_does_not_partially_apply_other_changes");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(&workspace, ["create", "Original title", "--json"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let created: Value =
        serde_json::from_str(&extract_json_payload(&create.stdout)).expect("create json");
    let id = created["id"].as_str().expect("issue id").to_string();

    let update = run_br(
        &workspace,
        [
            "update",
            &id,
            "--title",
            "Changed title",
            "--parent",
            "bd-missing",
        ],
        "update_invalid_parent",
    );
    assert!(
        !update.status.success(),
        "invalid parent update should fail"
    );

    let show = run_br(
        &workspace,
        ["show", &id, "--json"],
        "show_after_invalid_parent",
    );
    assert!(show.status.success(), "show failed: {}", show.stderr);
    let shown: Value =
        serde_json::from_str(&extract_json_payload(&show.stdout)).expect("show json");
    assert_eq!(shown[0]["title"].as_str(), Some("Original title"));
    assert!(shown[0]["parent"].is_null());
}

#[test]
fn e2e_update_self_parent_does_not_partially_apply_other_changes() {
    let _log = common::test_log("e2e_update_self_parent_does_not_partially_apply_other_changes");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(
        &workspace,
        ["create", "Self parent target", "--json"],
        "create",
    );
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let created: Value =
        serde_json::from_str(&extract_json_payload(&create.stdout)).expect("create json");
    let id = created["id"].as_str().expect("issue id").to_string();

    let update = run_br(
        &workspace,
        ["update", &id, "--status", "in_progress", "--parent", &id],
        "update_self_parent",
    );
    assert!(!update.status.success(), "self parent update should fail");

    let show = run_br(
        &workspace,
        ["show", &id, "--json"],
        "show_after_self_parent",
    );
    assert!(show.status.success(), "show failed: {}", show.stderr);
    let shown: Value =
        serde_json::from_str(&extract_json_payload(&show.stdout)).expect("show json");
    assert_eq!(shown[0]["status"].as_str(), Some("open"));
    assert!(shown[0]["parent"].is_null());
}

#[test]
fn e2e_dependency_errors() {
    let _log = common::test_log("e2e_dependency_errors");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let issue_a = run_br(&workspace, ["create", "Issue A"], "create_a");
    assert!(
        issue_a.status.success(),
        "create A failed: {}",
        issue_a.stderr
    );
    let id_a = parse_created_id(&issue_a.stdout);

    let issue_b = run_br(&workspace, ["create", "Issue B"], "create_b");
    assert!(
        issue_b.status.success(),
        "create B failed: {}",
        issue_b.stderr
    );
    let id_b = parse_created_id(&issue_b.stdout);

    let self_dep = run_br(&workspace, ["dep", "add", &id_a, &id_a], "dep_self");
    assert!(!self_dep.status.success(), "self dependency should fail");

    let add = run_br(&workspace, ["dep", "add", &id_a, &id_b], "dep_add");
    assert!(add.status.success(), "dep add failed: {}", add.stderr);

    let cycle = run_br(&workspace, ["dep", "add", &id_b, &id_a], "dep_cycle");
    assert!(!cycle.status.success(), "cycle dependency should fail");
}

#[test]
fn e2e_dep_add_blocks_ignores_non_blocking_cycle_edges() {
    let _log = common::test_log("e2e_dep_add_blocks_ignores_non_blocking_cycle_edges");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let issue_a = run_br(&workspace, ["create", "Issue A"], "create_a");
    assert!(
        issue_a.status.success(),
        "create A failed: {}",
        issue_a.stderr
    );
    let id_a = parse_created_id(&issue_a.stdout);

    let issue_b = run_br(&workspace, ["create", "Issue B"], "create_b");
    assert!(
        issue_b.status.success(),
        "create B failed: {}",
        issue_b.stderr
    );
    let id_b = parse_created_id(&issue_b.stdout);

    let related = run_br(
        &workspace,
        ["dep", "add", &id_a, &id_b, "--type", "related"],
        "dep_related",
    );
    assert!(
        related.status.success(),
        "related dep add failed: {}",
        related.stderr
    );

    let blocks = run_br(
        &workspace,
        ["dep", "add", &id_b, &id_a, "--type", "blocks"],
        "dep_blocks",
    );
    assert!(
        blocks.status.success(),
        "blocking dep should ignore non-blocking related edge: {}",
        blocks.stderr
    );
}

#[test]
fn e2e_sync_invalid_orphans() {
    let _log = common::test_log("e2e_sync_invalid_orphans");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(&workspace, ["create", "Sync issue"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);

    let flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush");
    assert!(
        flush.status.success(),
        "sync flush failed: {}",
        flush.stderr
    );

    let bad_orphans = run_br(
        &workspace,
        ["sync", "--import-only", "--force", "--orphans", "weird"],
        "sync_bad_orphans",
    );
    assert!(
        !bad_orphans.status.success(),
        "invalid orphans mode should fail"
    );
}

#[test]
fn e2e_sync_rename_prefix_applies_after_missing_db_recovery_with_force() {
    let _log =
        common::test_log("e2e_sync_rename_prefix_applies_after_missing_db_recovery_with_force");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let set_prefix = run_br(
        &workspace,
        ["config", "set", "issue_prefix=target"],
        "config_set_issue_prefix",
    );
    assert!(
        set_prefix.status.success(),
        "config set failed: {}",
        set_prefix.stderr
    );

    let create = run_br(&workspace, ["create", "Seed issue"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let original_id = parse_created_id(&create.stdout);
    let mismatched_id = format!(
        "other-{}",
        original_id
            .split_once('-')
            .map(|(_, remainder)| remainder)
            .expect("created issue id should include a prefix")
    );

    let flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush");
    assert!(
        flush.status.success(),
        "sync flush failed: {}",
        flush.stderr
    );

    let issues_path = workspace.root.join(".beads").join("issues.jsonl");
    let jsonl = fs::read_to_string(&issues_path).expect("read issues jsonl");
    fs::write(&issues_path, jsonl.replace(&original_id, &mismatched_id)).expect("rewrite jsonl");

    let alt_db = workspace.root.join(".beads").join("auto-rebuilt-alt.db");
    let result = run_br(
        &workspace,
        [
            "--db",
            alt_db.to_str().expect("alt db path"),
            "sync",
            "--import-only",
            "--force",
            "--rename-prefix",
            "--json",
            "--no-auto-import",
            "--no-auto-flush",
        ],
        "sync_missing_db_rename_prefix_force",
    );
    assert!(
        result.status.success(),
        "rename-prefix import should succeed after deferring open-time recovery: {}",
        result.stderr
    );

    let payload = extract_json_payload(&result.stdout);
    let json: Value = serde_json::from_str(&payload).expect("parse import json");
    assert_eq!(json["created"].as_u64(), Some(1));

    let alt_storage = SqliteStorage::open(&alt_db).expect("open rebuilt alternate db");
    assert_eq!(
        alt_storage.count_all_issues().expect("count issues"),
        1,
        "alternate DB should be populated by the explicit rename-prefix import"
    );
    let imported_ids = alt_storage.get_all_ids().expect("all ids");
    assert_eq!(imported_ids.len(), 1);
    assert!(
        imported_ids[0].starts_with("target-"),
        "renamed import should use the configured prefix: {:?}",
        imported_ids
    );
    assert_ne!(
        imported_ids[0], mismatched_id,
        "rename-prefix import should rewrite mismatched IDs"
    );
}

#[test]
fn e2e_sync_rename_prefix_applies_after_missing_db_recovery_without_force() {
    let _log =
        common::test_log("e2e_sync_rename_prefix_applies_after_missing_db_recovery_without_force");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let set_prefix = run_br(
        &workspace,
        ["config", "set", "issue_prefix=target"],
        "config_set_issue_prefix",
    );
    assert!(
        set_prefix.status.success(),
        "config set failed: {}",
        set_prefix.stderr
    );

    let create = run_br(&workspace, ["create", "Seed issue"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let original_id = parse_created_id(&create.stdout);
    let mismatched_id = format!(
        "other-{}",
        original_id
            .split_once('-')
            .map(|(_, remainder)| remainder)
            .expect("created issue id should include a prefix")
    );

    let flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush");
    assert!(
        flush.status.success(),
        "sync flush failed: {}",
        flush.stderr
    );

    let issues_path = workspace.root.join(".beads").join("issues.jsonl");
    let jsonl = fs::read_to_string(&issues_path).expect("read issues jsonl");
    fs::write(&issues_path, jsonl.replace(&original_id, &mismatched_id)).expect("rewrite jsonl");

    let alt_db = workspace
        .root
        .join(".beads")
        .join("auto-rebuilt-plain-alt.db");
    let result = run_br(
        &workspace,
        [
            "--db",
            alt_db.to_str().expect("alt db path"),
            "sync",
            "--import-only",
            "--rename-prefix",
            "--json",
            "--no-auto-import",
            "--no-auto-flush",
        ],
        "sync_missing_db_plain_rename_prefix",
    );
    assert!(
        result.status.success(),
        "plain rename-prefix import should succeed after deferring open-time recovery: {}",
        result.stderr
    );

    let payload = extract_json_payload(&result.stdout);
    let json: Value = serde_json::from_str(&payload).expect("parse import json");
    assert_eq!(json["created"].as_u64(), Some(1));

    let alt_storage = SqliteStorage::open(&alt_db).expect("open rebuilt alternate db");
    assert_eq!(
        alt_storage.count_all_issues().expect("count issues"),
        1,
        "alternate DB should be populated by the explicit rename-prefix import"
    );
    let imported_ids = alt_storage.get_all_ids().expect("all ids");
    assert_eq!(imported_ids.len(), 1);
    assert!(
        imported_ids[0].starts_with("target-"),
        "renamed import should use the configured prefix: {:?}",
        imported_ids
    );
    assert_ne!(
        imported_ids[0], mismatched_id,
        "rename-prefix import should rewrite mismatched IDs"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn e2e_sync_rename_prefix_preserves_id_remainder_and_reports_mapping() {
    // Issue #442: `--rename-prefix` used to regenerate ids from scratch,
    // dropping descriptive slugs (`oldp-cargo-license-spdx-ay8` became
    // `newp-ay8`). It must instead replace only the prefix segment, collapse
    // a doubled prefix exactly once, fall back to generation only on
    // collision, and report every rewrite as a `prefix_renames` mapping.
    let _log =
        common::test_log("e2e_sync_rename_prefix_preserves_id_remainder_and_reports_mapping");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);
    let set_prefix = run_br(
        &workspace,
        ["config", "set", "issue_prefix=target"],
        "config_set_issue_prefix",
    );
    assert!(
        set_prefix.status.success(),
        "config set failed: {}",
        set_prefix.stderr
    );

    let make = |title: &str, label: &str| {
        let create = run_br(&workspace, ["create", title], label);
        assert!(create.status.success(), "create failed: {}", create.stderr);
        parse_created_id(&create.stdout)
    };
    let id_slugged = make("Slugged issue", "create_slugged");
    let id_doubled = make("Doubled issue", "create_doubled");
    let id_occupant = make("Collision occupant", "create_occupant");
    let id_challenger = make("Collision challenger", "create_challenger");
    let remainder = |id: &str| {
        id.split_once('-')
            .map(|(_, rest)| rest.to_string())
            .expect("created ids should carry a prefix")
    };
    let (rem_slugged, rem_doubled, rem_occupant) = (
        remainder(&id_slugged),
        remainder(&id_doubled),
        remainder(&id_occupant),
    );

    let dep = run_br(
        &workspace,
        ["dep", "add", &id_slugged, &id_doubled],
        "dep_add",
    );
    assert!(dep.status.success(), "dep add failed: {}", dep.stderr);
    let comment = run_br(
        &workspace,
        ["comments", "add", &id_slugged, "note before rename"],
        "comments_add",
    );
    assert!(
        comment.status.success(),
        "comments add failed: {}",
        comment.stderr
    );

    let flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush");
    assert!(
        flush.status.success(),
        "sync flush failed: {}",
        flush.stderr
    );

    // Rewrite the exported ids into a foreign prefix: a plain mismatch, a
    // doubled prefix, and a challenger whose preserved id would collide with
    // the occupant that keeps its matching `target-` id.
    let issues_path = workspace.root.join(".beads").join("issues.jsonl");
    let jsonl = fs::read_to_string(&issues_path).expect("read issues jsonl");
    let old_slugged = format!("legacy-{rem_slugged}");
    let old_doubled = format!("legacy-legacy-{rem_doubled}");
    let old_challenger = format!("legacy-{rem_occupant}");
    let rewritten = jsonl
        .replace(&id_slugged, &old_slugged)
        .replace(&id_doubled, &old_doubled)
        .replace(&id_challenger, &old_challenger);
    fs::write(&issues_path, rewritten).expect("rewrite jsonl");

    let alt_db = workspace.root.join(".beads").join("rename-receipt-alt.db");
    let result = run_br(
        &workspace,
        [
            "--db",
            alt_db.to_str().expect("alt db path"),
            "sync",
            "--import-only",
            "--rename-prefix",
            "--json",
            "--no-auto-import",
            "--no-auto-flush",
        ],
        "sync_rename_prefix_receipt",
    );
    assert!(
        result.status.success(),
        "rename-prefix import should succeed: {}",
        result.stderr
    );

    let payload = extract_json_payload(&result.stdout);
    let json: Value = serde_json::from_str(&payload).expect("parse import json");
    assert_eq!(json["created"].as_u64(), Some(4));
    let renames = json["prefix_renames"]
        .as_array()
        .expect("import JSON should carry the prefix_renames receipt");
    assert_eq!(renames.len(), 3, "receipt: {renames:?}");
    let entry = |old_id: &str| {
        renames
            .iter()
            .find(|entry| entry["old_id"].as_str() == Some(old_id))
            .unwrap_or_else(|| panic!("missing receipt entry for {old_id}: {renames:?}"))
    };

    let slugged_entry = entry(&old_slugged);
    assert_eq!(
        slugged_entry["new_id"].as_str(),
        Some(id_slugged.as_str()),
        "prefix rename must preserve the id remainder"
    );
    assert!(
        slugged_entry.get("fallback").is_none(),
        "preserved rename must not carry a fallback marker: {slugged_entry}"
    );

    let doubled_entry = entry(&old_doubled);
    assert_eq!(
        doubled_entry["new_id"].as_str(),
        Some(id_doubled.as_str()),
        "doubled prefix must collapse exactly once"
    );
    assert!(doubled_entry.get("fallback").is_none());

    let challenger_entry = entry(&old_challenger);
    let challenger_new = challenger_entry["new_id"]
        .as_str()
        .expect("challenger new_id");
    assert_ne!(
        challenger_new, id_occupant,
        "collision must not silently re-mint over the occupant"
    );
    assert!(challenger_new.starts_with("target-"));
    assert_eq!(
        challenger_entry["fallback"].as_str(),
        Some("regenerated-on-collision")
    );

    // The renamed rows landed under the preserved ids, references rewritten
    // and old ids stashed in external_ref.
    let alt_storage = SqliteStorage::open(&alt_db).expect("open alt db");
    let imported_ids = alt_storage.get_all_ids().expect("all ids");
    assert_eq!(imported_ids.len(), 4, "imported ids: {imported_ids:?}");
    for expected in [&id_slugged, &id_doubled, &id_occupant] {
        assert!(
            imported_ids.contains(expected),
            "missing {expected} in {imported_ids:?}"
        );
    }
    let slugged_issue = alt_storage
        .get_issue(&id_slugged)
        .expect("get renamed issue")
        .expect("renamed issue present");
    assert_eq!(
        slugged_issue.external_ref.as_deref(),
        Some(old_slugged.as_str()),
        "old id must be stashed in external_ref"
    );
    let deps = alt_storage
        .get_dependencies(&id_slugged)
        .expect("dependencies");
    assert!(
        deps.contains(&id_doubled),
        "dependency reference must follow the rename: {deps:?}"
    );
    let comments = alt_storage.get_comments(&id_slugged).expect("comments");
    assert_eq!(comments.len(), 1, "comment must follow the rename");
    assert_eq!(comments[0].issue_id, id_slugged);
}

#[test]
fn e2e_auto_flush_skips_silently_overwriting_conflict_markered_jsonl() {
    // Regression: post-command auto-flush used to unconditionally call
    // `export_to_jsonl_with_policy`, which overwrote any existing JSONL —
    // including unresolved `<<<<<<<` / `=======` / `>>>>>>>` regions from
    // a botched `git merge`. Auto-import's conflict-markers check catches
    // most of these before the mutation runs, but commands invoked with
    // `--no-auto-import` skip that guard entirely, leaving auto-flush as
    // the last line of defense. The fix teaches `auto_flush` itself to
    // skip when it sees merge markers, so the mutation still lands in the
    // DB but the JSONL on disk keeps its unresolved state for the
    // operator to fix.
    let _log =
        common::test_log("e2e_auto_flush_skips_silently_overwriting_conflict_markered_jsonl");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(&workspace, ["create", "Seed"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let issue_id = parse_created_id(&create.stdout);

    let seed_flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush_seed");
    assert!(
        seed_flush.status.success(),
        "initial flush failed: {}",
        seed_flush.stderr
    );

    // Drop the JSONL into a half-resolved merge-conflict state.
    let jsonl_path = workspace.root.join(".beads").join("issues.jsonl");
    let clean = fs::read_to_string(&jsonl_path).expect("read jsonl");
    let conflicted = format!("<<<<<<< HEAD\n{clean}=======\n{clean}>>>>>>> branch\n");
    fs::write(&jsonl_path, &conflicted).expect("write conflicted jsonl");
    let before_bytes = fs::read(&jsonl_path).expect("read conflicted jsonl");

    // Run a mutating command with `--no-auto-import` so the first line of
    // defense (auto-import's conflict-markers scan) is bypassed. The
    // mutation should still succeed against the DB, but auto-flush must
    // NOT overwrite the conflict-markered JSONL.
    let update = run_br(
        &workspace,
        ["--no-auto-import", "update", &issue_id, "--priority", "1"],
        "update_no_auto_import",
    );
    assert!(
        update.status.success(),
        "mutation should still succeed even though auto-flush is skipped: {}",
        update.stderr
    );

    // On-disk JSONL must still hold the conflict markers byte-for-byte.
    let after_bytes = fs::read(&jsonl_path).expect("reread jsonl");
    assert_eq!(
        before_bytes, after_bytes,
        "auto-flush must not rewrite a JSONL that contains unresolved merge-conflict markers"
    );
}

#[test]
fn e2e_auto_flush_failure_is_visible_in_json_mode() {
    let _log = common::test_log("e2e_auto_flush_failure_is_visible_in_json_mode");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(&workspace, ["create", "Visible flush debt"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let issue_id = parse_created_id(&create.stdout);

    let bad_jsonl = workspace
        .root
        .join(".beads")
        .join("beads.db")
        .join("issues.jsonl");
    let bad_jsonl = bad_jsonl.to_string_lossy().to_string();

    let update = run_br_with_env(
        &workspace,
        [
            "--json",
            "--no-auto-import",
            "update",
            &issue_id,
            "--priority",
            "1",
        ],
        [("BEADS_JSONL", bad_jsonl.as_str())],
        "update_bad_auto_flush_jsonl",
    );
    assert!(
        update.status.success(),
        "mutation should still succeed while surfacing auto-flush debt: {}",
        update.stderr
    );

    let warning_payload = extract_json_payload(&update.stderr);
    let warning: Value =
        serde_json::from_str(&warning_payload).expect("auto-flush warning should be JSON");
    assert_eq!(
        warning["warning"]["code"].as_str(),
        Some("AUTO_FLUSH_FAILED")
    );
    assert!(
        warning["warning"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("Mutation succeeded")),
        "warning should make the committed mutation explicit: {}",
        update.stderr
    );
    assert!(
        warning["warning"]["recovery"]
            .as_str()
            .is_some_and(|recovery| recovery.contains("br sync --flush-only")),
        "warning should tell operators how to repair export debt: {}",
        update.stderr
    );
    assert!(
        update.stdout.contains(&issue_id),
        "JSON stdout should still contain command output: {}",
        update.stdout
    );
}

#[test]
fn e2e_sync_flush_checks_conflict_markers_before_noop_short_circuit() {
    // Regression: `br sync --flush-only` can return early when the DB has
    // nothing dirty. That early return must not hide unresolved JSONL merge
    // markers, because a user running sync for safety should still be told
    // the working tree contains an unresolved beads data conflict.
    let _log = common::test_log("e2e_sync_flush_checks_conflict_markers_before_noop_short_circuit");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(&workspace, ["create", "Seed"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let _ = parse_created_id(&create.stdout);

    let first_flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush_initial");
    assert!(
        first_flush.status.success(),
        "initial flush should succeed: {}",
        first_flush.stderr
    );

    // Simulate a merge conflict by wrapping the clean JSONL in conflict
    // markers, as if `git merge` left the file in a half-resolved state.
    let jsonl_path = workspace.root.join(".beads").join("issues.jsonl");
    let clean = fs::read_to_string(&jsonl_path).expect("read jsonl");
    let conflicted = format!("<<<<<<< HEAD\n{clean}=======\n{clean}>>>>>>> branch\n");
    fs::write(&jsonl_path, &conflicted).expect("write conflicted jsonl");
    let before_size = fs::metadata(&jsonl_path).expect("stat jsonl").len();

    // A subsequent no-op flush must refuse with a conflict-markers error
    // before taking the "nothing to do" short-circuit.
    let flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush");
    assert!(
        !flush.status.success(),
        "flush should fail when JSONL contains conflict markers: stdout={} stderr={}",
        flush.stdout,
        flush.stderr
    );
    // Error goes to stderr, not stdout, so check the human-readable text
    // rather than trying to parse JSON from stdout.
    let lower = flush.stderr.to_lowercase();
    assert!(
        lower.contains("conflict") || lower.contains("marker"),
        "flush error should mention conflict markers, got stderr: {}",
        flush.stderr
    );

    // The JSONL on disk must still contain the conflict markers: if the
    // flush had overwritten it, the markers would be gone.
    let after = fs::read_to_string(&jsonl_path).expect("reread jsonl");
    assert!(
        after.contains("<<<<<<<"),
        "conflict markers must still be on disk after refused flush"
    );
    assert_eq!(
        fs::metadata(&jsonl_path).expect("stat jsonl").len(),
        before_size,
        "JSONL size must not change when flush refuses due to conflict markers"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn e2e_sync_rebuild_preserves_unflushed_tombstones_across_delegation() {
    // Regression: `br sync --import-only --rebuild` on an existing DB used
    // to lose tombstones that had not yet been flushed to JSONL. The
    // in-place path preserves them via `snapshot_tombstones` +
    // `restore_preserved_issues` across `reset_data_tables`, but the new
    // delegation path to `recover_database_from_jsonl` opens a fresh DB and
    // imports only what's in the JSONL. Unflushed tombstones therefore
    // vanished silently, taking their deletion-retention state with them.
    // The fix snapshots tombstones before delegation and restores them
    // after.
    let _log =
        common::test_log("e2e_sync_rebuild_preserves_unflushed_tombstones_across_delegation");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    // Create two issues so the rebuild has content to preserve.
    let keep = run_br(&workspace, ["create", "Keep"], "create_keep");
    assert!(keep.status.success(), "create keep failed: {}", keep.stderr);
    let keep_id = parse_created_id(&keep.stdout);

    let delete = run_br(&workspace, ["create", "Delete"], "create_delete");
    assert!(
        delete.status.success(),
        "create delete failed: {}",
        delete.stderr
    );
    let delete_id = parse_created_id(&delete.stdout);

    // Flush both as open so the JSONL reflects the pre-deletion state.
    let flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush");
    assert!(
        flush.status.success(),
        "sync flush failed: {}",
        flush.stderr
    );

    // Delete one issue WITHOUT flushing: the tombstone only lives in the
    // DB, the JSONL still shows `delete_id` as open.
    let delete_cmd = run_br(
        &workspace,
        ["delete", &delete_id, "--force", "--no-auto-flush"],
        "delete_no_flush",
    );
    assert!(
        delete_cmd.status.success(),
        "delete failed: {}",
        delete_cmd.stderr
    );

    // Run --rebuild. The delegation path fires because the DB exists, no
    // rename was requested, and the JSONL is available.
    let rebuild = run_br(
        &workspace,
        ["sync", "--import-only", "--rebuild", "--json"],
        "sync_rebuild",
    );
    assert!(
        rebuild.status.success(),
        "rebuild failed: {}",
        rebuild.stderr
    );

    // The surviving tombstone must still be queryable via `br show`. If the
    // delegation had silently wiped it, `show` would either report
    // "Issue not found" or return the resurrected-as-open version from the
    // JSONL.
    let show = run_br(&workspace, ["show", &delete_id, "--json"], "show_tombstone");
    assert!(
        show.status.success(),
        "tombstone lookup failed after --rebuild: {}",
        show.stderr
    );
    let payload = extract_json_payload(&show.stdout);
    let json: Value = serde_json::from_str(&payload).expect("parse show json");
    let record = if json.is_array() {
        json.as_array().and_then(|a| a.first()).cloned()
    } else {
        Some(json.clone())
    }
    .expect("show should return at least one record");
    assert_eq!(
        record["status"].as_str(),
        Some("tombstone"),
        "tombstone status was lost across --rebuild: {record}"
    );

    // The kept issue must still be open.
    let show_keep = run_br(&workspace, ["show", &keep_id, "--json"], "show_keep");
    assert!(
        show_keep.status.success(),
        "keep lookup failed: {}",
        show_keep.stderr
    );
    let payload = extract_json_payload(&show_keep.stdout);
    let json: Value = serde_json::from_str(&payload).expect("parse show keep json");
    let record = if json.is_array() {
        json.as_array().and_then(|a| a.first()).cloned()
    } else {
        Some(json.clone())
    }
    .expect("show should return at least one record");
    assert_eq!(record["status"].as_str(), Some("open"));

    // The preserved tombstone must remain dirty so a later flush writes the
    // deletion back to JSONL instead of incorrectly reporting "Nothing to
    // export". Without this, the rebuilt DB and JSONL silently diverge until
    // a future import/rebuild cycle resurrects the supposedly deleted issue.
    let status = run_br(
        &workspace,
        ["sync", "--status", "--json"],
        "status_after_rebuild",
    );
    assert!(
        status.status.success(),
        "status failed after rebuild: {}",
        status.stderr
    );
    let payload = extract_json_payload(&status.stdout);
    let json: Value = serde_json::from_str(&payload).expect("parse status json");
    assert_eq!(
        json["dirty_count"].as_u64(),
        Some(1),
        "the preserved tombstone should stay dirty until it is flushed"
    );

    let flush_after_rebuild = run_br(
        &workspace,
        ["sync", "--flush-only", "--json"],
        "flush_after_rebuild",
    );
    assert!(
        flush_after_rebuild.status.success(),
        "flush after rebuild failed: {}",
        flush_after_rebuild.stderr
    );
    let payload = extract_json_payload(&flush_after_rebuild.stdout);
    let json: Value = serde_json::from_str(&payload).expect("parse flush json");
    assert_eq!(
        json["cleared_dirty"].as_u64(),
        Some(1),
        "flush should report the single preserved tombstone dirty flag it cleared"
    );

    let issues_path = workspace.root.join(".beads").join("issues.jsonl");
    let jsonl = fs::read_to_string(&issues_path).expect("read rebuilt issues jsonl");
    let exported_issue_states: Vec<(String, String)> = jsonl
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let value: Value = serde_json::from_str(line).expect("parse exported issue line");
            (
                value["id"].as_str().expect("exported issue id").to_string(),
                value["status"]
                    .as_str()
                    .expect("exported issue status")
                    .to_string(),
            )
        })
        .collect();
    assert!(
        exported_issue_states
            .iter()
            .any(|(id, status)| id == &delete_id && status == "tombstone"),
        "flush after rebuild should export the preserved tombstone: {:?}",
        exported_issue_states
    );
    assert!(
        exported_issue_states
            .iter()
            .any(|(id, status)| id == &keep_id && status == "open"),
        "flush after rebuild should keep the surviving issue open: {:?}",
        exported_issue_states
    );

    let status_after_flush = run_br(
        &workspace,
        ["sync", "--status", "--json"],
        "status_after_flush",
    );
    assert!(
        status_after_flush.status.success(),
        "status failed after flush: {}",
        status_after_flush.stderr
    );
    let payload = extract_json_payload(&status_after_flush.stdout);
    let json: Value = serde_json::from_str(&payload).expect("parse post-flush status json");
    assert_eq!(
        json["dirty_count"].as_u64(),
        Some(0),
        "flush should clear the preserved tombstone's dirty flag"
    );
}

#[test]
fn e2e_sync_rebuild_with_rename_prefix_keeps_renamed_issues() {
    // Regression: `--rebuild --rename-prefix` used to wipe the DB. The
    // rebuild's orphan-cleanup pass compares the *raw* JSONL IDs (pre-rename)
    // against `storage.get_all_ids()` (post-rename). Every renamed issue
    // therefore looked like a "DB entry not present in JSONL" and got
    // deleted. The fix is to skip the orphan pass when `--rename-prefix`
    // rewrote the IDs the import just inserted, since the set-difference
    // comparison is no longer semantically meaningful.
    let _log = common::test_log("e2e_sync_rebuild_with_rename_prefix_keeps_renamed_issues");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let set_prefix = run_br(
        &workspace,
        ["config", "set", "issue_prefix=target"],
        "config_set_issue_prefix",
    );
    assert!(
        set_prefix.status.success(),
        "config set failed: {}",
        set_prefix.stderr
    );

    let create = run_br(&workspace, ["create", "Seed issue"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let original_id = parse_created_id(&create.stdout);
    let mismatched_id = format!(
        "other-{}",
        original_id
            .split_once('-')
            .map(|(_, remainder)| remainder)
            .expect("created issue id should include a prefix")
    );

    let flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush");
    assert!(
        flush.status.success(),
        "sync flush failed: {}",
        flush.stderr
    );

    let issues_path = workspace.root.join(".beads").join("issues.jsonl");
    let jsonl = fs::read_to_string(&issues_path).expect("read issues jsonl");
    fs::write(&issues_path, jsonl.replace(&original_id, &mismatched_id)).expect("rewrite jsonl");

    let result = run_br(
        &workspace,
        [
            "sync",
            "--import-only",
            "--rebuild",
            "--rename-prefix",
            "--json",
            "--no-auto-import",
            "--no-auto-flush",
        ],
        "sync_rebuild_rename_prefix",
    );
    assert!(
        result.status.success(),
        "--rebuild --rename-prefix should succeed: {}",
        result.stderr
    );

    let payload = extract_json_payload(&result.stdout);
    let json: Value = serde_json::from_str(&payload).expect("parse import json");
    assert_eq!(
        json["created"].as_u64(),
        Some(1),
        "expected the renamed issue to be inserted"
    );
    assert_eq!(
        json["orphans_removed"].as_u64(),
        Some(0),
        "orphan cleanup must not run when --rename-prefix rewrote IDs; otherwise every renamed issue is wiped"
    );

    let db_path = workspace.root.join(".beads").join("beads.db");
    let storage = SqliteStorage::open(&db_path).expect("open rebuilt db");
    assert_eq!(
        storage.count_all_issues().expect("count issues"),
        1,
        "DB must retain the renamed issue after --rebuild + --rename-prefix"
    );
    let ids = storage.get_all_ids().expect("all ids");
    assert_eq!(ids.len(), 1);
    assert!(
        ids[0].starts_with("target-"),
        "issue should carry the renamed prefix, got {:?}",
        ids
    );
    assert_ne!(
        ids[0], mismatched_id,
        "the renamed ID must differ from the pre-rename JSONL ID"
    );
}

#[test]
fn e2e_sync_auto_rebuild_plain_import_reports_recovery_result() {
    let _log = common::test_log("e2e_sync_auto_rebuild_plain_import_reports_recovery_result");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(&workspace, ["create", "Seed issue"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);

    let flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush");
    assert!(
        flush.status.success(),
        "sync flush failed: {}",
        flush.stderr
    );

    let alt_db = workspace
        .root
        .join(".beads")
        .join("auto-rebuilt-report-alt.db");
    let result = run_br(
        &workspace,
        [
            "--db",
            alt_db.to_str().expect("alt db path"),
            "sync",
            "--import-only",
            "--json",
            "--no-auto-import",
            "--no-auto-flush",
        ],
        "sync_auto_rebuild_plain_import",
    );
    assert!(
        result.status.success(),
        "plain import should succeed after open-time auto-rebuild: {}",
        result.stderr
    );

    let payload = extract_json_payload(&result.stdout);
    let json: Value = serde_json::from_str(&payload).expect("parse import json");
    assert_eq!(json["created"].as_u64(), Some(1));
    assert_eq!(json["updated"].as_u64(), Some(0));
    assert_eq!(json["blocked_cache_rebuilt"].as_bool(), Some(true));

    let alt_storage = SqliteStorage::open(&alt_db).expect("open rebuilt alternate db");
    assert_eq!(
        alt_storage.count_all_issues().expect("count issues"),
        1,
        "alternate DB should be populated by automatic recovery"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn e2e_sync_rename_prefix_clears_duplicate_external_ref_after_missing_db_recovery() {
    let _log = common::test_log(
        "e2e_sync_rename_prefix_clears_duplicate_external_ref_after_missing_db_recovery",
    );
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let set_prefix = run_br(
        &workspace,
        ["config", "set", "issue_prefix=target"],
        "config_set_issue_prefix",
    );
    assert!(
        set_prefix.status.success(),
        "config set failed: {}",
        set_prefix.stderr
    );

    let first = run_br(
        &workspace,
        ["create", "First issue", "--external-ref", "EXT-DUP"],
        "create_first",
    );
    assert!(
        first.status.success(),
        "create first failed: {}",
        first.stderr
    );
    let first_id = parse_created_id(&first.stdout);

    let second = run_br(&workspace, ["create", "Second issue"], "create_second");
    assert!(
        second.status.success(),
        "create second failed: {}",
        second.stderr
    );
    let second_id = parse_created_id(&second.stdout);

    let flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush");
    assert!(
        flush.status.success(),
        "sync flush failed: {}",
        flush.stderr
    );

    let issues_path = workspace.root.join(".beads").join("issues.jsonl");
    let updated = fs::read_to_string(&issues_path)
        .expect("read issues jsonl")
        .lines()
        .map(|line| {
            let mut value: Value = serde_json::from_str(line).expect("issue json");
            if value["id"].as_str() == Some(&second_id) {
                value["external_ref"] = Value::String("EXT-DUP".to_string());
            }
            serde_json::to_string(&value).expect("serialize issue json")
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&issues_path, format!("{updated}\n")).expect("rewrite jsonl");

    let alt_db = workspace
        .root
        .join(".beads")
        .join("auto-rebuilt-duplicate-extref-alt.db");
    let result = run_br(
        &workspace,
        [
            "--db",
            alt_db.to_str().expect("alt db path"),
            "sync",
            "--import-only",
            "--rename-prefix",
            "--json",
            "--no-auto-import",
            "--no-auto-flush",
        ],
        "sync_missing_db_duplicate_external_ref_cleanup",
    );
    assert!(
        result.status.success(),
        "rename-prefix duplicate external_ref cleanup should succeed after deferring open-time recovery: {}",
        result.stderr
    );

    let alt_storage = SqliteStorage::open(&alt_db).expect("open rebuilt alternate db");
    assert_eq!(
        alt_storage.count_all_issues().expect("count issues"),
        2,
        "alternate DB should be populated by the explicit import"
    );
    let retained = [&first_id, &second_id]
        .into_iter()
        .filter(|id| {
            alt_storage
                .get_issue(id)
                .expect("query imported issue")
                .and_then(|issue| issue.external_ref)
                .as_deref()
                == Some("EXT-DUP")
        })
        .count();
    let cleared = [&first_id, &second_id]
        .into_iter()
        .filter(|id| {
            alt_storage
                .get_issue(id)
                .expect("query imported issue")
                .and_then(|issue| issue.external_ref)
                .is_none()
        })
        .count();
    assert_eq!(
        retained, 1,
        "exactly one duplicate external_ref should be preserved"
    );
    assert_eq!(
        cleared, 1,
        "exactly one duplicate external_ref should be cleared"
    );
}

#[test]
fn e2e_sync_explicit_rename_rebuild_failed_import_restores_original_corrupt_db_family() {
    let _log = common::test_log(
        "e2e_sync_explicit_rename_rebuild_failed_import_restores_original_corrupt_db_family",
    );
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let set_prefix = run_br(
        &workspace,
        ["config", "set", "issue_prefix=target"],
        "config_set_issue_prefix",
    );
    assert!(
        set_prefix.status.success(),
        "config set failed: {}",
        set_prefix.stderr
    );

    let issues_path = workspace.root.join(".beads").join("issues.jsonl");
    fs::write(&issues_path, "{\"id\":\"broken\"\n").expect("write malformed jsonl");

    let alt_db = workspace
        .root
        .join(".beads")
        .join("deferred-recovery-restore-alt.db");
    let original_bytes = b"not a sqlite database but should be restored".to_vec();
    fs::write(&alt_db, &original_bytes).expect("write corrupt alt db");

    let result = run_br(
        &workspace,
        [
            "--db",
            alt_db.to_str().expect("alt db path"),
            "sync",
            "--import-only",
            "--rename-prefix",
            "--rebuild",
            "--json",
            "--no-auto-import",
            "--no-auto-flush",
        ],
        "sync_failed_deferred_recovery_restore",
    );
    assert!(
        !result.status.success(),
        "malformed JSONL should fail explicit import after deferred recovery"
    );
    assert!(
        result.stdout.contains("Invalid JSON"),
        "unexpected stdout: {}",
        result.stdout
    );

    let restored_bytes = fs::read(&alt_db).expect("read restored alt db");
    assert_eq!(
        restored_bytes, original_bytes,
        "failed deferred import should restore the original corrupt db bytes"
    );
}

/// Salvage and prefix interpretation are not permission to replace database
/// authority. A bad header makes the normal engine open fail while leaving
/// the original table pages, including facts absent from JSONL, recoverable.
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_sync_salvage_and_rename_preserve_unreadable_database_authority() {
    for mode in ["--skip-invalid-records", "--rename-prefix"] {
        let workspace = BrWorkspace::new();
        let init = run_br(&workspace, ["init", "--prefix", "target"], "init");
        assert!(init.status.success(), "{init:?}");
        let created = run_br(
            &workspace,
            [
                "create",
                "Authoritative database-only issue",
                "--json",
                "--no-auto-import",
                "--no-auto-flush",
            ],
            "create_local_authority",
        );
        assert!(created.status.success(), "{created:?}");
        let issue: Value = serde_json::from_str(&extract_json_payload(&created.stdout)).unwrap();
        let id = issue["id"].as_str().unwrap();
        let comment = run_br(
            &workspace,
            [
                "comments",
                "add",
                id,
                "Database-only history must survive import refusal",
                "--no-auto-import",
                "--no-auto-flush",
            ],
            "seed_local_history",
        );
        assert!(comment.status.success(), "{comment:?}");
        let beads = workspace.root.join(".beads");
        let seed_db = beads.join("beads.db");
        let db = beads.join("unreadable-existing.db");
        let connection = Connection::open(seed_db.to_string_lossy().into_owned()).unwrap();
        for sql in [
            "INSERT INTO config (key, value) VALUES ('compact_model', 'database-only-model')",
            "CREATE TABLE operator_evidence (id INTEGER PRIMARY KEY, payload BLOB)",
            "INSERT INTO operator_evidence VALUES (37, X'00FF1020')",
            "PRAGMA wal_checkpoint(TRUNCATE)",
        ] {
            connection.execute(sql).unwrap();
        }
        let event_count = connection.query("SELECT COUNT(*) FROM events").unwrap()[0]
            .get(0)
            .and_then(SqliteValue::as_integer)
            .unwrap();
        assert!(event_count >= 2, "the fixture must have history to lose");
        connection.close().unwrap();
        if let Ok(wal) = fs::read(beads.join("beads.db-wal")) {
            assert!(
                wal.len() <= 32,
                "fixture main must contain all committed pages"
            );
        }
        let original = fs::read(&seed_db).unwrap();
        assert!(original.starts_with(b"SQLite format 3\0"));
        let mut damaged = original.clone();
        damaged[0] = b'!';
        // An alternate family has no derived sidecars from the seed. The
        // failed opener is specifically the damaged signature, independent
        // of WAL-index or namespace admission behavior.
        fs::write(&db, &damaged).unwrap();

        let mut incoming = common::fixtures::issue("Incoming source-only issue");
        incoming.id = if mode == "--rename-prefix" {
            "legacy-incoming".to_string()
        } else {
            "target-incoming".to_string()
        };
        let mut source = format!("{}\n", serde_json::to_string(&incoming).unwrap());
        if mode == "--skip-invalid-records" {
            source.push_str("{ malformed source row\n");
        }
        fs::write(beads.join("issues.jsonl"), &source).unwrap();
        let protected = || {
            [
                "beads.db",
                "beads.db-wal",
                "beads.db-journal",
                "unreadable-existing.db",
                "unreadable-existing.db-wal",
                "unreadable-existing.db-journal",
                "issues.jsonl",
                "issues.history.jsonl",
                "config.yaml",
                "metadata.json",
            ]
            .map(|name| {
                let bytes = match fs::read(beads.join(name)) {
                    Ok(bytes) => Some(bytes),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => panic!("cannot inspect {name}: {error}"),
                };
                (name, bytes)
            })
        };
        let before = protected();
        assert!(!beads.join(".br_recovery").exists());
        let db_argument = db.to_str().unwrap();
        let refused = run_br(
            &workspace,
            ["--db", db_argument, "sync", "--import-only", mode, "--json"],
            "refuse_unproven_existing_database_replacement",
        );
        assert_eq!(refused.status.code(), Some(6), "{mode}: {refused:?}");
        let error: Value = serde_json::from_str(&extract_json_payload(&refused.stdout)).unwrap();
        assert_eq!(error["error"]["code"], "SYNC_CONFLICT");
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains("preservation"), "{message}");
        assert!(message.contains("database was not replaced"), "{message}");
        assert_eq!(protected(), before, "{mode} changed authoritative payloads");
        assert!(!beads.join(".br_recovery").exists());

        // Repair only a disposable inspection copy's known signature. Exact
        // source-byte equality above proves all original columns and rowids
        // survived; this query also demonstrates retained issue/history/config
        // authority that the proposed JSONL replacement could not represent.
        let inspection = tempfile::tempdir().unwrap();
        let inspected_db = inspection.path().join("retained.db");
        let mut retained = fs::read(&db).unwrap();
        retained[..16].copy_from_slice(&original[..16]);
        assert_eq!(retained, original);
        fs::write(&inspected_db, retained).unwrap();
        let connection = Connection::open(inspected_db.to_string_lossy().into_owned()).unwrap();
        let issues = connection
            .query("SELECT id FROM issues ORDER BY id")
            .unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].get(0).and_then(SqliteValue::as_text), Some(id));
        assert_eq!(
            connection.query("SELECT COUNT(*) FROM events").unwrap()[0]
                .get(0)
                .and_then(SqliteValue::as_integer),
            Some(event_count)
        );
        assert_eq!(
            connection
                .query("SELECT value FROM config WHERE key = 'compact_model'")
                .unwrap()[0]
                .get(0)
                .and_then(SqliteValue::as_text),
            Some("database-only-model")
        );
        assert_eq!(
            connection
                .query("SELECT hex(payload) FROM operator_evidence WHERE id = 37")
                .unwrap()[0]
                .get(0)
                .and_then(SqliteValue::as_text),
            Some("00FF1020")
        );
        connection.close().unwrap();
    }
}

#[test]
fn e2e_sync_rename_prefix_validation_failure_restores_original_corrupt_db_family() {
    let _log = common::test_log(
        "e2e_sync_rename_prefix_validation_failure_restores_original_corrupt_db_family",
    );
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let set_prefix = run_br(
        &workspace,
        ["config", "set", "issue_prefix=target"],
        "config_set_issue_prefix",
    );
    assert!(
        set_prefix.status.success(),
        "config set failed: {}",
        set_prefix.stderr
    );

    let external_dir = workspace.root.join("external-jsonl");
    fs::create_dir_all(&external_dir).expect("create external dir");
    let external_jsonl = external_dir.join("metadata.jsonl");
    fs::write(
        &external_jsonl,
        "{\"id\":\"legacy-1\",\"title\":\"External metadata JSONL\",\"status\":\"open\",\"priority\":2,\"issue_type\":\"task\",\"created_at\":\"2026-01-01T00:00:00Z\",\"updated_at\":\"2026-01-01T00:00:00Z\"}\n",
    )
    .expect("write external jsonl");

    let metadata_path = workspace.root.join(".beads").join("metadata.json");
    let metadata_json = format!(
        r#"{{"database":"beads.db","jsonl_export":"{}"}}"#,
        external_jsonl.display()
    );
    fs::write(&metadata_path, metadata_json).expect("write metadata");

    let alt_db = workspace
        .root
        .join(".beads")
        .join("deferred-recovery-validation-restore-alt.db");
    let original_bytes = b"not a sqlite database but should survive validation failure".to_vec();
    fs::write(&alt_db, &original_bytes).expect("write corrupt alt db");

    let result = run_br(
        &workspace,
        [
            "--db",
            alt_db.to_str().expect("alt db path"),
            "sync",
            "--import-only",
            "--rename-prefix",
            "--json",
            "--no-auto-import",
            "--no-auto-flush",
        ],
        "sync_failed_deferred_recovery_validation_restore",
    );
    assert!(
        !result.status.success(),
        "external metadata JSONL without allow flag should fail validation"
    );
    let combined = format!("{}{}", result.stdout, result.stderr);
    assert!(
        combined.contains("external")
            || combined.contains("allow-external-jsonl")
            || combined.contains("outside"),
        "unexpected validation failure output: {combined}"
    );

    let restored_bytes = fs::read(&alt_db).expect("read restored alt db");
    assert_eq!(
        restored_bytes, original_bytes,
        "validation failure after deferred recovery should restore the original corrupt db bytes"
    );
}

#[test]
fn e2e_sync_rename_prefix_validation_failure_does_not_create_missing_db() {
    let _log =
        common::test_log("e2e_sync_rename_prefix_validation_failure_does_not_create_missing_db");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let external_dir = workspace.root.join("external-jsonl");
    fs::create_dir_all(&external_dir).expect("create external dir");
    let external_jsonl = external_dir.join("metadata.jsonl");
    fs::write(
        &external_jsonl,
        "{\"id\":\"legacy-1\",\"title\":\"External metadata JSONL\",\"status\":\"open\",\"priority\":2,\"issue_type\":\"task\",\"created_at\":\"2026-01-01T00:00:00Z\",\"updated_at\":\"2026-01-01T00:00:00Z\"}\n",
    )
    .expect("write external jsonl");

    let metadata_path = workspace.root.join(".beads").join("metadata.json");
    let metadata_json = format!(
        r#"{{"database":"beads.db","jsonl_export":"{}"}}"#,
        external_jsonl.display()
    );
    fs::write(&metadata_path, metadata_json).expect("write metadata");

    let alt_db = workspace
        .root
        .join(".beads")
        .join("deferred-recovery-validation-missing-alt.db");
    assert!(
        !alt_db.exists(),
        "precondition: alternate db should start missing"
    );

    let result = run_br(
        &workspace,
        [
            "--db",
            alt_db.to_str().expect("alt db path"),
            "sync",
            "--import-only",
            "--rename-prefix",
            "--json",
            "--no-auto-import",
            "--no-auto-flush",
        ],
        "sync_failed_deferred_recovery_validation_missing_db",
    );
    assert!(
        !result.status.success(),
        "external metadata JSONL without allow flag should fail validation"
    );
    let combined = format!("{}{}", result.stdout, result.stderr);
    assert!(
        combined.contains("external")
            || combined.contains("allow-external-jsonl")
            || combined.contains("outside"),
        "unexpected validation failure output: {combined}"
    );
    assert!(
        !alt_db.exists(),
        "validation failure should not create a fresh alternate db"
    );
}

#[test]
fn e2e_sync_rename_prefix_import_failure_does_not_leave_missing_db_created() {
    let _log =
        common::test_log("e2e_sync_rename_prefix_import_failure_does_not_leave_missing_db_created");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let set_prefix = run_br(
        &workspace,
        ["config", "set", "issue_prefix=target"],
        "config_set_issue_prefix",
    );
    assert!(
        set_prefix.status.success(),
        "config set failed: {}",
        set_prefix.stderr
    );

    let issues_path = workspace.root.join(".beads").join("issues.jsonl");
    fs::write(&issues_path, "{\"id\":\"broken\"\n").expect("write malformed jsonl");

    let alt_db = workspace
        .root
        .join(".beads")
        .join("deferred-recovery-import-missing-alt.db");
    assert!(
        !alt_db.exists(),
        "precondition: alternate db should start missing"
    );

    let result = run_br(
        &workspace,
        [
            "--db",
            alt_db.to_str().expect("alt db path"),
            "sync",
            "--import-only",
            "--rename-prefix",
            "--json",
            "--no-auto-import",
            "--no-auto-flush",
        ],
        "sync_failed_deferred_recovery_import_missing_db",
    );
    assert!(
        !result.status.success(),
        "malformed JSONL should fail explicit import after deferred recovery"
    );
    assert!(
        result.stdout.contains("Invalid JSON"),
        "unexpected stdout: {}",
        result.stdout
    );
    assert!(
        !alt_db.exists(),
        "failed deferred import should not leave a fresh alternate db behind when none existed before"
    );
}

#[test]
fn e2e_sync_export_guards() {
    let _log = common::test_log("e2e_sync_export_guards");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let beads_dir = workspace.root.join(".beads");
    let issues_path = beads_dir.join("issues.jsonl");

    // Empty DB guard: JSONL has content but DB has zero issues.
    fs::write(&issues_path, "{\"id\":\"bd-ghost\"}\n").expect("write jsonl");
    let flush_guard = run_br(&workspace, ["sync", "--flush-only"], "sync_flush_guard");
    assert!(
        !flush_guard.status.success(),
        "expected empty DB guard failure"
    );
    assert!(
        flush_guard
            .stderr
            .contains("Refusing to export empty database"),
        "missing empty DB guard message"
    );
    // Reset JSONL to avoid guard on the seed export.
    fs::write(&issues_path, "").expect("reset jsonl");

    // Stale DB guard: JSONL has an ID missing from DB.
    let create = run_br(&workspace, ["create", "Stale guard issue"], "create_stale");
    assert!(create.status.success(), "create failed: {}", create.stderr);

    let flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush_seed");
    assert!(
        flush.status.success(),
        "sync flush failed: {}",
        flush.stderr
    );

    let mut contents = fs::read_to_string(&issues_path).expect("read jsonl");
    // Use a complete Issue JSON (not just {"id":"bd-missing"}) to avoid parse errors during auto-import
    contents.push_str("{\"id\":\"bd-missing\",\"title\":\"Ghost issue\",\"status\":\"open\",\"priority\":2,\"issue_type\":\"task\",\"created_at\":\"2026-01-01T00:00:00Z\",\"updated_at\":\"2026-01-01T00:00:00Z\"}\n");
    fs::write(&issues_path, contents).expect("append jsonl");

    // Use --no-auto-import and --allow-stale to prevent bd-missing from being imported into DB
    let create2 = run_br(
        &workspace,
        ["create", "Dirty issue", "--no-auto-import", "--allow-stale"],
        "create_dirty",
    );
    assert!(
        create2.status.success(),
        "create failed: {}",
        create2.stderr
    );

    // The flush should fail because JSONL has bd-missing but DB doesn't
    let flush_stale = run_br(&workspace, ["sync", "--flush-only"], "sync_flush_stale");
    assert!(
        !flush_stale.status.success(),
        "expected stale DB guard failure"
    );
    assert!(
        flush_stale
            .stderr
            .contains("Refusing to export stale database"),
        "missing stale DB guard message"
    );
}

#[test]
fn e2e_ambiguous_id() {
    let _log = common::test_log("e2e_ambiguous_id");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let mut ids: Vec<String> = Vec::new();
    let mut attempt = 0;
    let mut ambiguous_prefix: Option<String> = None;

    while ambiguous_prefix.is_none() && attempt < 30 {
        let title = format!("Ambiguous {attempt}");
        let create = run_br(&workspace, ["create", &title], "create_ambiguous");
        assert!(create.status.success(), "create failed: {}", create.stderr);
        let id = parse_created_id(&create.stdout);
        ids.push(id);

        // Check for first-character collisions (matches how the resolver
        // uses contains() -- a single char matches any hash containing it).
        // The hash is the last `-` segment: workspace prefixes contain `-`.
        for i in 0..ids.len() {
            for j in (i + 1)..ids.len() {
                let hash_i = ids[i].rsplit('-').next().unwrap_or("");
                let hash_j = ids[j].rsplit('-').next().unwrap_or("");
                if !hash_i.is_empty()
                    && !hash_j.is_empty()
                    && hash_i.chars().next() == hash_j.chars().next()
                {
                    let common_char = hash_i.chars().next().unwrap();
                    ambiguous_prefix = Some(common_char.to_string());
                    break;
                }
            }
            if ambiguous_prefix.is_some() {
                break;
            }
        }

        attempt += 1;
    }

    let ambiguous_input = ambiguous_prefix.expect("failed to find ambiguous prefix");

    let show = run_br(&workspace, ["show", &ambiguous_input], "show_ambiguous");
    assert!(!show.status.success(), "ambiguous id should fail");
}

#[test]
fn e2e_lint_before_init_fails() {
    let _log = common::test_log("e2e_lint_before_init_fails");
    let workspace = BrWorkspace::new();
    let lint = run_br(&workspace, ["lint"], "lint_before_init");
    assert!(!lint.status.success());
}

#[test]
fn e2e_lint_clean_output_when_no_warnings() {
    let _log = common::test_log("e2e_lint_clean_output_when_no_warnings");
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "lint_clean_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let description = "## Acceptance Criteria\n- done";
    create_issue_with_description(
        &workspace,
        "Task with criteria",
        Some("task"),
        Some(description),
        "lint_clean_create",
    );

    let lint = run_br(&workspace, ["lint"], "lint_clean_run");
    assert!(
        lint.status.success(),
        "lint should succeed: {}",
        lint.stderr
    );
    assert!(lint.stdout.contains("No template warnings found"));
}

#[test]
fn e2e_lint_bug_missing_sections_json() {
    let _log = common::test_log("e2e_lint_bug_missing_sections_json");
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "lint_bug_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    create_issue_with_description(
        &workspace,
        "Bug with missing sections",
        Some("bug"),
        Some("Bug report"),
        "lint_bug_create",
    );

    let json = run_lint_json(&workspace, vec!["lint".to_string()], "lint_bug_json");
    assert_eq!(json["total"].as_u64(), Some(2));
    assert_eq!(json["issues"].as_u64(), Some(1));
    let missing = json["results"][0]["missing"]
        .as_array()
        .expect("missing array");
    let missing_text: Vec<String> = missing
        .iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect();
    assert!(missing_text.contains(&"## Steps to Reproduce".to_string()));
    assert!(missing_text.contains(&"## Acceptance Criteria".to_string()));
}

#[test]
fn e2e_lint_multiple_issues_aggregate_warnings() {
    let _log = common::test_log("e2e_lint_multiple_issues_aggregate_warnings");
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "lint_multi_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    create_issue_with_description(
        &workspace,
        "Bug missing sections",
        Some("bug"),
        Some("Bug report"),
        "lint_multi_bug",
    );
    create_issue_with_description(
        &workspace,
        "Task missing criteria",
        Some("task"),
        Some("Task description"),
        "lint_multi_task",
    );

    let json = run_lint_json(&workspace, vec!["lint".to_string()], "lint_multi_json");
    assert_eq!(json["issues"].as_u64(), Some(2));
    assert_eq!(json["total"].as_u64(), Some(3));
}

#[test]
fn e2e_lint_text_output_exit_code() {
    let _log = common::test_log("e2e_lint_text_output_exit_code");
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "lint_text_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    create_issue_with_description(
        &workspace,
        "Bug missing sections",
        Some("bug"),
        Some("Bug report"),
        "lint_text_bug",
    );

    let lint = run_br(&workspace, ["lint"], "lint_text_run");
    assert!(!lint.status.success());
    assert!(lint.stdout.contains("Template warnings"));
}

#[test]
fn e2e_lint_status_all_includes_closed() {
    let _log = common::test_log("e2e_lint_status_all_includes_closed");
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "lint_closed_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let id = create_issue_with_description(
        &workspace,
        "Closed bug",
        Some("bug"),
        Some("Bug report"),
        "lint_closed_bug",
    );

    let close = run_br(
        &workspace,
        ["close", &id, "--reason", "done"],
        "lint_closed_close",
    );
    assert!(close.status.success(), "close failed: {}", close.stderr);

    let json = run_lint_json(
        &workspace,
        vec![
            "lint".to_string(),
            "--status".to_string(),
            "all".to_string(),
        ],
        "lint_closed_json",
    );
    assert_eq!(json["issues"].as_u64(), Some(1));
}

#[test]
fn e2e_lint_type_filter_limits_results() {
    let _log = common::test_log("e2e_lint_type_filter_limits_results");
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "lint_type_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    create_issue_with_description(
        &workspace,
        "Bug missing sections",
        Some("bug"),
        Some("Bug report"),
        "lint_type_bug",
    );
    create_issue_with_description(
        &workspace,
        "Task with criteria",
        Some("task"),
        Some("## Acceptance Criteria\n- done"),
        "lint_type_task",
    );

    let json = run_lint_json(
        &workspace,
        vec!["lint".to_string(), "--type".to_string(), "bug".to_string()],
        "lint_type_json",
    );
    assert_eq!(json["issues"].as_u64(), Some(1));
    assert_eq!(json["results"][0]["type"].as_str(), Some("bug"));
}

#[test]
fn e2e_lint_ids_only_lints_selected() {
    let _log = common::test_log("e2e_lint_ids_only_lints_selected");
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "lint_ids_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let bug_id = create_issue_with_description(
        &workspace,
        "Bug missing sections",
        Some("bug"),
        Some("Bug report"),
        "lint_ids_bug",
    );
    create_issue_with_description(
        &workspace,
        "Task missing criteria",
        Some("task"),
        Some("Task description"),
        "lint_ids_task",
    );

    let json = run_lint_json(
        &workspace,
        vec!["lint".to_string(), bug_id.clone()],
        "lint_ids_json",
    );
    assert_eq!(json["issues"].as_u64(), Some(1));
    assert_eq!(json["results"][0]["id"].as_str(), Some(bug_id.as_str()));
}

#[test]
fn e2e_lint_skips_types_without_required_sections() {
    let _log = common::test_log("e2e_lint_skips_types_without_required_sections");
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "lint_skip_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    create_issue_with_description(
        &workspace,
        "Chore without requirements",
        Some("chore"),
        Some("No requirements"),
        "lint_skip_chore",
    );

    let json = run_lint_json(&workspace, vec!["lint".to_string()], "lint_skip_json");
    assert_eq!(json["issues"].as_u64(), Some(0));
    assert_eq!(json["total"].as_u64(), Some(0));
}

// === Structured JSON Error Output Tests ===

/// Parse structured error JSON from stderr.
/// This handles the case where log lines may precede the JSON output.
fn parse_error_json(stderr: &str) -> Option<Value> {
    // First try parsing the whole stderr as JSON
    if let Ok(json) = serde_json::from_str(stderr) {
        return Some(json);
    }

    // If that fails, look for a JSON object starting with '{'
    // This handles cases where log lines precede the JSON output
    if let Some(start) = stderr.find('{') {
        let json_part = &stderr[start..];
        if let Ok(json) = serde_json::from_str(json_part) {
            return Some(json);
        }
    }

    None
}

/// Verify error JSON has required fields.
fn verify_error_structure(json: &Value) -> bool {
    let error = json.get("error");
    if error.is_none() {
        return false;
    }
    let error = error.unwrap();

    // Required fields
    error.get("code").is_some()
        && error.get("message").is_some()
        && error.get("retryable").is_some()
}

#[test]
fn e2e_structured_error_not_initialized() {
    let _log = common::test_log("e2e_structured_error_not_initialized");
    let workspace = BrWorkspace::new();

    // Don't init - test NOT_INITIALIZED error
    let result = run_br(&workspace, ["list", "--json"], "list_not_init_json");
    assert!(!result.status.success());
    assert_eq!(result.status.code(), Some(2), "exit code should be 2");

    let json = parse_error_json(&result.stdout).expect("should be valid JSON");
    assert!(verify_error_structure(&json), "missing required fields");

    let error = &json["error"];
    assert_eq!(error["code"], "NOT_INITIALIZED");
    assert!(!error["retryable"].as_bool().unwrap());
    assert!(error["hint"].as_str().unwrap().contains("br init"));
}

#[test]
fn e2e_partially_applied_close_batch_does_not_exit_zero() {
    assert_partial_close_error_checkpoints(false);
}

#[test]
fn e2e_partially_applied_close_batch_json_checkpoints_before_error_exit() {
    assert_partial_close_error_checkpoints(true);
}

fn assert_partial_close_error_checkpoints(json: bool) {
    // The process-level half of the defect. `br close <blocked> <closeable>`
    // exited 0 while printing "Warning: Skipped ..." and leaving the blocked
    // issue untouched, because the terminal error was gated on
    // `closed_count == 0`. docs/agent/ERRORS.md tells callers to parse stdout
    // precisely when the exit code is 0, so the transcript — which shows an
    // unqualified "✓ Closed" and nothing else — was certified authoritative.
    //
    // This asserts the real ExitStatus of the real binary, not a Result, and
    // then reads the record back rather than trusting the output. Under the old
    // predicate it fails at the exit-code assertion with `Some(0)`.
    let _log = common::test_log("e2e_partially_applied_close_batch_does_not_exit_zero");
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "partial_close_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = |title: &str, label: &str| {
        let result = run_br(&workspace, ["create", title, "-p", "2"], label);
        assert!(result.status.success(), "{title}: {}", result.stderr);
        parse_created_id(&result.stdout)
    };
    let blocker_id = create("Blocker issue", "partial_close_create_blocker");

    let blocked_id = create("Blocked issue", "partial_close_create_blocked");

    let free_id = create("Independently closeable issue", "partial_close_create_free");

    let dep_add = run_br(
        &workspace,
        ["dep", "add", &blocked_id, &blocker_id],
        "partial_close_dep_add",
    );
    assert!(
        dep_add.status.success(),
        "dep add failed: {}",
        dep_add.stderr
    );

    // One id is refused, the other closes. The batch is partially applied.
    let mut args = vec!["close", &blocked_id, &free_id, "--reason", "partial batch"];
    if json {
        args.push("--json");
    }
    let close = run_br(&workspace, args, "partial_close_batch");

    assert!(
        !close.status.success(),
        "a partially applied batch must not report success; stdout={} stderr={}",
        close.stdout,
        close.stderr
    );
    assert_eq!(
        close.status.code(),
        Some(3),
        "partial close should exit 3, not 0; stdout={} stderr={}",
        close.stdout,
        close.stderr
    );

    if json {
        let documents = serde_json::Deserializer::from_str(&close.stdout)
            .into_iter::<Value>()
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("partial batch payload followed by the structured error");
        assert_eq!(documents.len(), 2, "{}", close.stdout);
        assert_eq!(documents[0]["closed"][0]["id"], free_id);
        assert_eq!(documents[0]["skipped"][0]["id"], blocked_id);
        assert_eq!(documents[1]["error"]["code"], "CLOSE_INCOMPLETE");
        assert_eq!(documents[1]["error"]["retryable"], false);
        assert_eq!(documents[1]["error"]["context"]["closed"], 1);
        assert_eq!(documents[1]["error"]["context"]["skipped"], 1);
        assert!(close.stderr.is_empty(), "{}", close.stderr);
    }

    // Check before any later engine open can checkpoint the failed command's
    // WAL. This isolated workspace has no peer openers. A clean exit can leave
    // a 32-byte WAL header, but must drain frames from its committed close.
    // The old process-exit path stranded 82,432 bytes and left the main file's
    // issue status at "open", despite reporting that the issue was closed.
    let wal_path = workspace.root.join(".beads/beads.db-wal");
    let wal_bytes = fs::metadata(&wal_path)
        .map(|metadata| metadata.len())
        .unwrap_or_else(|error| {
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
            0
        });
    assert!(
        wal_bytes <= 32,
        "partial close must checkpoint before error exit; WAL has {wal_bytes} bytes"
    );

    // The record is the authority, not the transcript: one closed, one refused.
    let show_blocked = run_br(
        &workspace,
        ["show", &blocked_id, "--json"],
        "partial_close_show_blocked",
    );
    assert!(
        show_blocked.status.success(),
        "show blocked failed: {}",
        show_blocked.stderr
    );
    assert!(
        show_blocked.stdout.contains("\"status\":\"open\""),
        "the blocked issue must still be open, got: {}",
        show_blocked.stdout
    );

    let show_free = run_br(
        &workspace,
        ["show", &free_id, "--json"],
        "partial_close_show_free",
    );
    assert!(
        show_free.status.success(),
        "show free failed: {}",
        show_free.stderr
    );
    assert!(
        show_free.stdout.contains("\"status\":\"closed\""),
        "the closeable issue should have closed, got: {}",
        show_free.stdout
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn e2e_transition_required_fields_are_structured_fresh_and_atomic() {
    let _log = common::test_log("e2e_transition_required_fields_are_structured_fresh_and_atomic");
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "required_fields_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);
    let issue = run_br(
        &workspace,
        ["create", "Review candidate"],
        "required_fields_create",
    );
    assert!(issue.status.success(), "create failed: {}", issue.stderr);
    let id = parse_created_id(&issue.stdout);
    let claim = run_br(
        &workspace,
        ["update", &id, "--status", "in_progress"],
        "required_fields_claim",
    );
    assert!(claim.status.success(), "claim failed: {}", claim.stderr);
    let old_comment = run_br(
        &workspace,
        [
            "comments",
            "add",
            &id,
            "--message",
            "historical review note",
        ],
        "required_fields_old_comment",
    );
    assert!(
        old_comment.status.success(),
        "historical comment failed: {}",
        old_comment.stderr
    );

    fs::write(
        workspace.root.join(".beads").join("policy.yaml"),
        r#"
workflow:
  required_fields:
    "in_progress -> in_review":
      - acceptance_criteria
      - transition_comment
"#,
    )
    .expect("write required-fields policy");

    let missing_comment = run_br(
        &workspace,
        [
            "update",
            &id,
            "--status",
            "in_review",
            "--acceptance-criteria",
            "- [x] Exercised",
            "--json",
        ],
        "required_fields_missing_comment",
    );
    assert!(!missing_comment.status.success());
    assert_eq!(missing_comment.status.code(), Some(4));
    let json = parse_error_json(&missing_comment.stdout).expect("structured policy error");
    assert!(verify_error_structure(&json));
    assert_eq!(json["error"]["code"], "POLICY_VIOLATION");
    assert_eq!(json["error"]["context"]["issue_id"], id);
    let violations = json["error"]["context"]["violations"]
        .as_array()
        .expect("violations");
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0]["gate"], "transition_comment_missing");
    assert_eq!(
        violations[0]["detail"]["required_field"],
        "transition_comment"
    );

    let unchecked = run_br(
        &workspace,
        [
            "update",
            &id,
            "--status",
            "in_review",
            "--acceptance-criteria",
            "- [ ] Still pending",
            "--transition-comment",
            "fresh attempt",
        ],
        "required_fields_unchecked_human",
    );
    assert!(!unchecked.status.success());
    assert!(unchecked.stderr.contains("acceptance criteria"));
    assert!(unchecked.stderr.contains("unchecked"));

    let storage = SqliteStorage::open(&workspace.root.join(".beads").join("beads.db"))
        .expect("open storage after rejected transitions");
    let unchanged = storage.get_issue(&id).unwrap().unwrap();
    assert_eq!(unchanged.status.as_str(), "in_progress");
    assert!(unchanged.acceptance_criteria.is_none());
    assert_eq!(storage.get_comments(&id).unwrap().len(), 1);
    drop(storage);

    let accepted = run_br(
        &workspace,
        [
            "update",
            &id,
            "--status",
            "in_review",
            "--acceptance-criteria",
            "- [x] Exercised",
            "--transition-comment",
            "fresh attempt",
        ],
        "required_fields_accepted",
    );
    assert!(
        accepted.status.success(),
        "update failed: {}",
        accepted.stderr
    );
    let storage = SqliteStorage::open(&workspace.root.join(".beads").join("beads.db"))
        .expect("open storage after accepted transition");
    let transitioned = storage.get_issue(&id).unwrap().unwrap();
    assert_eq!(transitioned.status.as_str(), "in_review");
    assert_eq!(
        transitioned.acceptance_criteria.as_deref(),
        Some("- [x] Exercised")
    );
    let comments = storage.get_comments(&id).unwrap();
    assert_eq!(comments.len(), 2);
    assert_eq!(comments[1].body, "fresh attempt");
}

#[test]
fn e2e_acceptance_presence_uses_prospective_content_without_completing_it() {
    let workspace = acceptance_presence_workspace();
    for (index, criteria) in ["- [ ] Implement", "- [x] Verified", "Planning prose"]
        .into_iter()
        .enumerate()
    {
        let id = create_presence_draft(&workspace, &format!("Planning {index}"), "Stored prose");
        let transition = run_br(
            &workspace,
            [
                "update",
                &id,
                "--status",
                "planning",
                "--acceptance-criteria",
                criteria,
                "--transition-comment",
                "Begin planning",
                "--json",
            ],
            &format!("presence_accept_{index}"),
        );
        assert!(transition.status.success(), "{transition:?}");
        let show = run_br(&workspace, ["show", &id, "--json"], "presence_show");
        assert!(show.status.success(), "{show:?}");
        let rows: Value = serde_json::from_str(&show.stdout).unwrap();
        assert_eq!(rows[0]["status"], "planning");
        assert_eq!(rows[0]["acceptance_criteria"], criteria);
        let comments = run_br(
            &workspace,
            ["comments", "list", &id, "--json"],
            "presence_comments",
        );
        assert!(comments.status.success(), "{comments:?}");
        let comments: Value = serde_json::from_str(&comments.stdout).unwrap();
        assert_eq!(comments.as_array().unwrap().len(), 1);
        assert_eq!(comments[0]["text"], "Begin planning");
        if index == 0 {
            let review = run_br(
                &workspace,
                ["update", &id, "--status", "review", "--json"],
                "presence_review",
            );
            assert_eq!(review.status.code(), Some(4), "{review:?}");
            let error: Value = serde_json::from_str(&review.stdout).unwrap();
            assert_eq!(
                error["error"]["context"]["violations"][0]["gate"],
                "transition_acceptance_criteria_unchecked"
            );
        }
    }
}

/// GitHub #493: a refused non-close transition must not be worded as a
/// close. Both the JSON `message` and the human stderr rendering name the
/// issue and the actual `draft -> planning` edge instead.
#[test]
fn e2e_presence_refusal_on_non_close_transition_is_not_worded_as_closing() {
    let workspace = acceptance_presence_workspace();
    let create = run_br(
        &workspace,
        ["create", "No criteria yet", "--status", "draft", "--json"],
        "presence_wording_create",
    );
    assert!(create.status.success(), "{create:?}");
    let created: Value = serde_json::from_str(&create.stdout).unwrap();
    let id = created["id"].as_str().unwrap().to_owned();

    let refused_json = run_br(
        &workspace,
        [
            "update",
            &id,
            "--status",
            "planning",
            "--transition-comment",
            "Begin planning",
            "--json",
        ],
        "presence_wording_json",
    );
    assert_eq!(refused_json.status.code(), Some(4), "{refused_json:?}");
    let error: Value = serde_json::from_str(&refused_json.stdout).unwrap();
    assert_eq!(error["error"]["code"], "POLICY_VIOLATION");
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with(&format!("Policy violation for {id}: ")),
        "{message}"
    );
    assert!(
        message.contains("transition 'draft -> planning'"),
        "{message}"
    );
    assert!(!message.contains("closing"), "{message}");
    assert_eq!(
        error["error"]["context"]["violations"][0]["detail"]["required_field"],
        "acceptance_criteria_present"
    );

    let refused_human = run_br(
        &workspace,
        [
            "update",
            &id,
            "--status",
            "planning",
            "--transition-comment",
            "Begin planning",
        ],
        "presence_wording_human",
    );
    assert!(!refused_human.status.success(), "{refused_human:?}");
    assert!(
        refused_human.stderr.contains("Policy violation for"),
        "{}",
        refused_human.stderr
    );
    assert!(
        refused_human
            .stderr
            .contains("transition 'draft -> planning'"),
        "{}",
        refused_human.stderr
    );
    assert!(
        !refused_human.stderr.contains("closing"),
        "{}",
        refused_human.stderr
    );

    let show = run_br(&workspace, ["show", &id, "--json"], "presence_wording_show");
    assert!(show.status.success(), "{show:?}");
    let rows: Value = serde_json::from_str(&show.stdout).unwrap();
    assert_eq!(rows[0]["status"], "draft");
}

#[test]
fn e2e_acceptance_presence_refusals_preserve_batch_fields_comments_and_export() {
    let workspace = acceptance_presence_workspace();
    let valid = create_presence_draft(&workspace, "Has criteria", "- [ ] Still pending");
    let missing = create_presence_draft(&workspace, "Missing criteria", "");
    let snapshot = || {
        let show = run_br(
            &workspace,
            ["show", &valid, &missing, "--json"],
            "presence_batch_state",
        );
        assert!(show.status.success(), "{show:?}");
        let issues: Value = serde_json::from_str(&show.stdout).unwrap();
        let storage = SqliteStorage::open(&workspace.root.join(".beads/beads.db")).unwrap();
        let audit = serde_json::json!({
            "valid_events": storage.get_events(&valid, 0).unwrap(),
            "missing_events": storage.get_events(&missing, 0).unwrap(),
            "valid_comments": storage.get_comments(&valid).unwrap(),
            "missing_comments": storage.get_comments(&missing).unwrap(),
            "dirty": storage.get_dirty_issue_metadata().unwrap(),
        });
        drop(storage);
        let jsonl = fs::read(workspace.root.join(".beads/issues.jsonl")).unwrap();
        eprintln!(
            "{}",
            serde_json::json!({"kind": "presence_batch_state",
            "workspace": workspace.root, "issues": issues, "audit": audit,
            "jsonl": String::from_utf8_lossy(&jsonl)})
        );
        (issues, audit, jsonl)
    };
    let before = snapshot();
    for (first, second) in [(&valid, &missing), (&missing, &valid)] {
        for replacement in [None, Some(""), Some(" \n\t ")] {
            let mut args = vec![
                "update",
                first,
                second,
                "--status",
                "planning",
                "--transition-comment",
                "Must roll back",
                "--json",
            ];
            if let Some(criteria) = replacement {
                args.extend(["--acceptance-criteria", criteria]);
                let guarded = run_br(&workspace, args.clone(), "presence_overwrite_guard");
                assert_eq!(guarded.status.code(), Some(4), "{guarded:?}");
                let error: Value = serde_json::from_str(&guarded.stdout).unwrap();
                assert_eq!(error["error"]["code"], "VALIDATION_FAILED");
                assert_eq!(error["error"]["context"]["field"], "update");
                assert_eq!(
                    snapshot(),
                    before,
                    "overwrite refusal changed persisted state"
                );
                // Force authorizes replacing the text; it must not bypass policy.
                args.push("--force");
            }
            let refused = run_br(&workspace, args, "presence_batch_refused");
            assert_eq!(refused.status.code(), Some(4), "{refused:?}");
            let error: Value = serde_json::from_str(&refused.stdout).unwrap();
            assert_eq!(error["error"]["code"], "POLICY_VIOLATION");
            assert_eq!(
                error["error"]["context"]["violations"][0]["detail"]["required_field"],
                "acceptance_criteria_present"
            );
            assert_eq!(snapshot(), before, "rejected batch changed persisted state");
        }
    }
    let no_comment = run_br(
        &workspace,
        [
            "update",
            &valid,
            "--status",
            "planning",
            "--acceptance-criteria",
            "Replacement",
            "--json",
        ],
        "presence_missing_comment",
    );
    assert_eq!(no_comment.status.code(), Some(4), "{no_comment:?}");
    let error: Value = serde_json::from_str(&no_comment.stdout).unwrap();
    assert_eq!(
        error["error"]["context"]["violations"][0]["gate"],
        "transition_comment_missing"
    );
    assert_eq!(snapshot(), before);
}

fn prerequisite_database_state(
    workspace: &BrWorkspace,
) -> (std::collections::BTreeMap<String, String>, Vec<u8>) {
    use beads_rust::franken_sync::SqliteValue;
    use beads_rust::franken_sync::compat::{OpenFlags, open_with_flags};

    let connection = open_with_flags(
        &workspace.root.join(".beads/beads.db").to_string_lossy(),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let tables = connection
        .query("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap();
    let mut state = std::collections::BTreeMap::new();
    for row in tables {
        let name = row.get(0).and_then(SqliteValue::as_text).unwrap();
        let sql = format!(
            "SELECT * FROM \"{}\" ORDER BY rowid",
            name.replace('"', "\"\"")
        );
        state.insert(
            name.to_owned(),
            format!("{:?}", connection.query(&sql).unwrap()),
        );
    }
    connection.close().unwrap();
    let jsonl = fs::read(workspace.root.join(".beads/issues.jsonl")).unwrap();
    eprintln!(
        "{}",
        serde_json::json!({"kind": "prerequisite_database_state",
        "workspace": workspace.root, "tables": state, "jsonl": String::from_utf8_lossy(&jsonl)})
    );
    (state, jsonl)
}

#[test]
fn e2e_prerequisites_refuse_prospective_invalid_batches_without_any_persisted_change() {
    let workspace = acceptance_presence_workspace();
    fs::write(workspace.root.join(".beads/policy.yaml"), "workflow:\n  required_fields:\n    handoff: [prerequisites_complete, acceptance_criteria_present, transition_comment]\n").unwrap();
    let first = create_presence_draft(&workspace, "Prepared schema", "- [ ] Implement schema");
    let second = create_presence_draft(&workspace, "Prepared API", "- [ ] Implement API");
    let populated = run_br(
        &workspace,
        [
            "update",
            &first,
            "--prerequisites",
            "- [x] Schema reviewed",
            "--json",
        ],
        "prereq_populate",
    );
    assert!(populated.status.success(), "{populated:?}");
    let before = prerequisite_database_state(&workspace);
    for (left, right) in [(&first, &second), (&second, &first)] {
        for replacement in [
            None,
            Some(""),
            Some(" \t\n"),
            Some("All done"),
            Some("- [x] One\n- [ ] Two"),
        ] {
            let mut args = vec![
                "update",
                left,
                right,
                "--status",
                "handoff",
                "--transition-comment",
                "Fresh handoff",
                "--json",
            ];
            if let Some(value) = replacement {
                args.extend(["--prerequisites", value, "--force"]);
            }
            let refused = run_br(&workspace, args, "prereq_batch_refused");
            assert_eq!(refused.status.code(), Some(4), "{refused:?}");
            let error: Value = serde_json::from_str(&refused.stdout).unwrap();
            assert_eq!(error["error"]["code"], "POLICY_VIOLATION");
            assert_eq!(
                error["error"]["context"]["violations"][0]["gate"],
                "transition_prerequisites_incomplete"
            );
            assert_eq!(
                prerequisite_database_state(&workspace),
                before,
                "old stored values or vacuous prose admitted {replacement:?}"
            );
        }
    }
    let fixed = run_br(
        &workspace,
        [
            "update",
            &second,
            "--prerequisites",
            "* [X] API reviewed",
            "--json",
        ],
        "prereq_fix_invalid",
    );
    assert!(fixed.status.success(), "{fixed:?}");
    let completed = run_br(
        &workspace,
        [
            "update",
            &second,
            &first,
            "--status",
            "handoff",
            "--transition-comment",
            "Actual handoff",
            "--json",
        ],
        "prereq_batch_positive",
    );
    assert!(completed.status.success(), "{completed:?}");
    let storage = SqliteStorage::open(&workspace.root.join(".beads/beads.db")).unwrap();
    for (id, criteria, prerequisite) in [
        (&first, "- [ ] Implement schema", "- [x] Schema reviewed"),
        (&second, "- [ ] Implement API", "* [X] API reviewed"),
    ] {
        assert_stored_prerequisite_handoff(&storage, id, criteria, prerequisite);
    }
    drop(storage);
    let _ = prerequisite_database_state(&workspace);
}

fn assert_stored_prerequisite_handoff(
    storage: &SqliteStorage,
    id: &str,
    criteria: &str,
    prerequisite: &str,
) {
    let issue = storage.get_issue(id).unwrap().unwrap();
    assert_eq!(issue.status.as_str(), "handoff");
    assert_eq!(issue.acceptance_criteria.as_deref(), Some(criteria));
    assert_eq!(issue.prerequisites.as_deref(), Some(prerequisite));
    let comments = storage.get_comments(id).unwrap();
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].body, "Actual handoff");
    assert_eq!(
        storage
            .get_events(id, 0)
            .unwrap()
            .iter()
            .filter(|event| event.event_type == beads_rust::model::EventType::StatusChanged)
            .count(),
        1
    );
}

fn assert_prerequisite_policy_refusal(
    workspace: &BrWorkspace,
    args: &[&str],
    code: &str,
    gate: Option<&str>,
) {
    let before = prerequisite_database_state(workspace);
    let output = run_br(workspace, args.iter().copied(), "prereq_composed_refusal");
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let error: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(error["error"]["code"], code, "{error}");
    if let Some(gate) = gate {
        assert!(
            error["error"]["context"]["violations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|violation| violation["gate"] == gate),
            "{error}"
        );
    }
    assert_eq!(prerequisite_database_state(workspace), before);
}

fn composed_prerequisite_workspace() -> (BrWorkspace, String, String) {
    let workspace = acceptance_presence_workspace();
    let first = create_presence_draft(&workspace, "First prepared issue", "- [ ] Deliver first");
    let second = create_presence_draft(&workspace, "Second prepared issue", "- [ ] Deliver second");
    let fields = run_br(
        &workspace,
        [
            "update",
            &first,
            &second,
            "--prerequisites",
            "- [x] API available",
            "--json",
        ],
        "prereq_composed_fields",
    );
    assert!(fields.status.success(), "{fields:?}");
    fs::write(
        workspace.root.join(".beads/policy.yaml"),
        r#"
workflow:
  strict: true
  statuses: [draft, handoff, closed]
  required_fields:
    handoff: [acceptance_criteria_present, prerequisites_complete, transition_comment]
    closed: [acceptance_criteria, prerequisites_complete, transition_comment]
  gates:
    "draft -> handoff":
      require_all: [ci_green]
  capacity:
    statuses:
      handoff:
        hard: 1
close_policy:
  require_acceptance_criteria_satisfied:
    enabled: true
"#,
    )
    .unwrap();
    (workspace, first, second)
}

fn assert_prerequisite_comment_and_gate_requirements(
    workspace: &BrWorkspace,
    first: &str,
    second: &str,
) {
    assert_prerequisite_policy_refusal(
        workspace,
        &["update", first, "--status", "handoff", "--force", "--json"],
        "POLICY_VIOLATION",
        Some("transition_comment_missing"),
    );
    assert_prerequisite_policy_refusal(
        workspace,
        &[
            "update",
            first,
            "--status",
            "handoff",
            "--transition-comment",
            "Gate missing",
            "--force",
            "--json",
        ],
        "POLICY_VIOLATION",
        Some("gate_ci_green"),
    );
    for id in [first, second] {
        let report = run_br(
            workspace,
            [
                "gate",
                "report",
                id,
                "--gate",
                "ci_green",
                "--provider",
                "ci",
                "--status",
                "pass",
                "--to",
                "handoff",
                "--json",
            ],
            "prereq_composed_gate",
        );
        assert!(report.status.success(), "{report:?}");
    }
    // Even completed preparation and a gate pass cannot supply a fresh comment.
    assert_prerequisite_policy_refusal(
        workspace,
        &["update", first, "--status", "handoff", "--force", "--json"],
        "POLICY_VIOLATION",
        Some("transition_comment_missing"),
    );
}

#[test]
fn e2e_completed_prerequisites_preserve_comment_gate_capacity_and_close_requirements() {
    let (workspace, first, second) = composed_prerequisite_workspace();
    assert_prerequisite_comment_and_gate_requirements(&workspace, &first, &second);
    let first_handoff = run_br(
        &workspace,
        [
            "update",
            &first,
            "--status",
            "handoff",
            "--transition-comment",
            "Ready to implement",
            "--json",
        ],
        "prereq_composed_handoff",
    );
    assert!(first_handoff.status.success(), "{first_handoff:?}");
    assert_prerequisite_policy_refusal(
        &workspace,
        &[
            "update",
            &second,
            "--status",
            "handoff",
            "--transition-comment",
            "Capacity full",
            "--force",
            "--json",
        ],
        "WORKFLOW_CAPACITY_EXCEEDED",
        None,
    );
    assert_prerequisite_policy_refusal(
        &workspace,
        &[
            "close",
            &first,
            "--transition-comment",
            "Acceptance still pending",
            "--force",
            "--json",
        ],
        "POLICY_VIOLATION",
        Some("acceptance_criteria_unchecked"),
    );
    let checked = run_br(
        &workspace,
        ["update", &first, "--check-acceptance", "1", "--json"],
        "prereq_composed_complete",
    );
    assert!(checked.status.success(), "{checked:?}");
    let closed = run_br(
        &workspace,
        [
            "close",
            &first,
            "--transition-comment",
            "Delivery verified",
            "--json",
        ],
        "prereq_composed_close",
    );
    assert!(closed.status.success(), "{closed:?}");
    let next = run_br(
        &workspace,
        [
            "update",
            &second,
            "--status",
            "handoff",
            "--transition-comment",
            "Slot now free",
            "--json",
        ],
        "prereq_composed_next",
    );
    assert!(next.status.success(), "{next:?}");
    let storage = SqliteStorage::open(&workspace.root.join(".beads/beads.db")).unwrap();
    assert_eq!(
        storage.get_issue(&first).unwrap().unwrap().status.as_str(),
        "closed"
    );
    let remaining = storage.get_issue(&second).unwrap().unwrap();
    assert_eq!(remaining.status.as_str(), "handoff");
    assert_eq!(
        remaining.acceptance_criteria.as_deref(),
        Some("- [ ] Deliver second")
    );
    assert_eq!(
        remaining.prerequisites.as_deref(),
        Some("- [x] API available")
    );
}

fn acceptance_presence_workspace() -> BrWorkspace {
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "presence_init");
    assert!(init.status.success(), "{init:?}");
    fs::write(
        workspace.root.join(".beads/policy.yaml"),
        "workflow:\n  required_fields:\n    planning: [acceptance_criteria_present, transition_comment]\n    review: [acceptance_criteria]\n",
    )
    .unwrap();
    workspace
}

fn create_presence_draft(workspace: &BrWorkspace, title: &str, criteria: &str) -> String {
    let create = run_br(
        workspace,
        [
            "create",
            title,
            "--status",
            "draft",
            "--acceptance-criteria",
            criteria,
            "--json",
        ],
        "presence_create",
    );
    assert!(create.status.success(), "{create:?}");
    let issue: Value = serde_json::from_str(&create.stdout).unwrap();
    issue["id"].as_str().unwrap().to_owned()
}

fn class_transition_workspace(open_capacity: usize) -> BrWorkspace {
    let workspace = BrWorkspace::new();
    class_cli(&workspace, &["init"]);
    fs::write(
        workspace.root.join(".beads/policy.yaml"),
        format!(
            r#"workflow:
  strict: true
  statuses: [draft, planned, open, in_progress, review, closed]
  transitions:
    initial: [draft]
    draft: [planned]
    planned: [open]
    open: [in_progress, draft]
    in_progress: [review]
    review: [closed]
    closed: [draft]
  class_transitions:
    - {{issue_type: bug, from: draft, to: open}}
  entry_routes:
    - {{label: triage, to: open}}
  required_fields:
    "draft -> open": [acceptance_criteria_present, transition_comment]
  gates:
    "draft -> open":
      require_all: [ci_green]
      require_if:
        - label: security
          gate: security_review
  capacity:
    statuses:
      open: {{hard: {open_capacity}}}
close_policy:
  require_acceptance_criteria_satisfied:
    enabled: true
"#
        ),
    )
    .unwrap();
    workspace
}

fn class_cli(workspace: &BrWorkspace, args: &[&str]) -> Value {
    let mut args = args.to_vec();
    args.push("--json");
    let output = run_br(workspace, args, "class_transition_command");
    assert!(output.status.success(), "{output:?}");
    serde_json::from_str(&output.stdout).unwrap()
}

fn class_draft(workspace: &BrWorkspace, title: &str, kind: Option<&str>, criteria: &str) -> String {
    let mut args = vec![
        "create",
        title,
        "--status",
        "draft",
        "--acceptance-criteria",
        criteria,
        "--labels",
        "security",
    ];
    if let Some(kind) = kind {
        args.extend(["--type", kind]);
    }
    class_cli(workspace, &args)["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn class_gate(workspace: &BrWorkspace, id: &str, gate: &str, status: &str) {
    class_cli(
        workspace,
        &[
            "gate",
            "report",
            id,
            "--gate",
            gate,
            "--provider",
            "ci",
            "--status",
            status,
            "--to",
            "open",
        ],
    );
}

fn prepare_class_gates(workspace: &BrWorkspace, id: &str) {
    for gate in ["ci_green", "security_review"] {
        class_gate(workspace, id, gate, "pass");
    }
}

#[test]
fn e2e_class_transitions_preserve_initial_global_and_strict_routes() {
    let workspace = class_transition_workspace(1);
    let bug = class_draft(&workspace, "Matching bug", Some("bug"), "- [x] Reviewed");
    let task = class_draft(&workspace, "Default task", None, "- [x] Reviewed");
    let unknown = class_draft(
        &workspace,
        "Unknown class",
        Some("undone_work"),
        "- [x] Reviewed",
    );
    assert_prerequisite_policy_refusal(
        &workspace,
        &[
            "create",
            "Cannot skip initial",
            "--type",
            "bug",
            "--status",
            "open",
            "--json",
        ],
        "VALIDATION_FAILED",
        None,
    );
    for id in [&bug, &task, &unknown] {
        prepare_class_gates(&workspace, id);
    }
    for id in [&task, &unknown] {
        assert_prerequisite_policy_refusal(
            &workspace,
            &[
                "update",
                id,
                "--status",
                "open",
                "--transition-comment",
                "Not a bug",
                "--force",
                "--json",
            ],
            "VALIDATION_FAILED",
            None,
        );
    }
    for status in ["review", "closed", "unlisted_status"] {
        assert_prerequisite_policy_refusal(
            &workspace,
            &[
                "update",
                &bug,
                "--status",
                status,
                "--transition-comment",
                "Only the named edge",
                "--force",
                "--json",
            ],
            "VALIDATION_FAILED",
            None,
        );
    }
    class_cli(
        &workspace,
        &[
            "update",
            &bug,
            "--status",
            "open",
            "--transition-comment",
            "Class edge approved",
            "--actor",
            "class-router",
        ],
    );
    assert_class_transition_and_global_route(&workspace, &bug, &task);
}

#[test]
fn e2e_entry_routes_require_both_existing_relation_and_configured_label() {
    let workspace = class_transition_workspace(4);
    let anchor = class_draft(
        &workspace,
        "Existing triage anchor",
        None,
        "- [ ] Anchor work remains",
    );

    // Neither half of the provenance pair is sufficient by itself.
    assert_prerequisite_policy_refusal(
        &workspace,
        &[
            "create",
            "Label only cannot skip initial",
            "--status",
            "open",
            "--labels",
            "triage",
            "--json",
        ],
        "VALIDATION_FAILED",
        None,
    );
    assert_prerequisite_policy_refusal(
        &workspace,
        &[
            "create",
            "Relation only cannot skip initial",
            "--status",
            "open",
            "--deps",
            &format!("discovered-from:{anchor}"),
            "--json",
        ],
        "VALIDATION_FAILED",
        None,
    );

    // An external reference is not an existing tracked bead and cannot
    // authorize the entry route even with the right label.
    assert_prerequisite_policy_refusal(
        &workspace,
        &[
            "create",
            "External relation cannot authorize",
            "--status",
            "open",
            "--labels",
            "triage",
            "--deps",
            "related:external:ticket-42",
            "--json",
        ],
        "VALIDATION_FAILED",
        None,
    );

    // The configured label plus a relation that resolves to the existing
    // anchor admits exactly the configured initial status.
    let admitted = class_cli(
        &workspace,
        &[
            "create",
            "Provenance-backed triage bug",
            "--status",
            "open",
            "--labels",
            "TRIAGE",
            "--deps",
            &format!("discovered-from:{anchor}"),
        ],
    );
    let admitted_id = admitted["id"].as_str().unwrap().to_owned();
    assert_eq!(admitted["status"], "open");

    let storage = SqliteStorage::open(&workspace.root.join(".beads/beads.db")).unwrap();
    let stored = storage.get_issue(&admitted_id).unwrap().unwrap();
    assert_eq!(stored.status.as_str(), "open");
    let labels = storage.get_labels(&admitted_id).unwrap();
    assert!(
        labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case("triage")),
        "{labels:?}"
    );
    let dependencies = storage.get_dependencies(&admitted_id).unwrap();
    assert!(
        dependencies.iter().any(|dependency| dependency == &anchor),
        "{dependencies:?}"
    );
    drop(storage);

    assert_prerequisite_policy_refusal(
        &workspace,
        &[
            "create",
            "Route target is exact",
            "--status",
            "planned",
            "--labels",
            "triage",
            "--deps",
            &format!("discovered-from:{anchor}"),
            "--json",
        ],
        "VALIDATION_FAILED",
        None,
    );
}

fn assert_class_transition_and_global_route(workspace: &BrWorkspace, bug: &str, task: &str) {
    let storage = SqliteStorage::open(&workspace.root.join(".beads/beads.db")).unwrap();
    let admitted = storage.get_issue(bug).unwrap().unwrap();
    assert_eq!(admitted.issue_type.as_str(), "bug");
    assert_eq!(admitted.status.as_str(), "open");
    let events = storage.get_events(bug, 0).unwrap();
    let transitions: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == beads_rust::model::EventType::StatusChanged)
        .collect();
    assert_eq!(transitions.len(), 1);
    assert_eq!(transitions[0].actor, "class-router");
    assert_eq!(transitions[0].old_value.as_deref(), Some("draft"));
    assert_eq!(transitions[0].new_value.as_deref(), Some("open"));
    drop(storage);
    class_cli(workspace, &["update", bug, "--status", "draft"]);
    class_cli(workspace, &["update", task, "--status", "planned"]);
    class_cli(workspace, &["update", task, "--status", "open"]);
    assert_eq!(
        class_cli(workspace, &["show", task])[0]["issue_type"],
        "task"
    );
}

#[test]
fn e2e_class_transitions_use_prospective_types_and_commit_corrected_batches() {
    let workspace = class_transition_workspace(2);
    let bug = class_draft(&workspace, "Original bug", Some("bug"), "- [ ] Deliver bug");
    let task = class_draft(&workspace, "Original task", None, "- [ ] Deliver task");
    for id in [&bug, &task] {
        prepare_class_gates(&workspace, id);
    }
    assert_prerequisite_policy_refusal(
        &workspace,
        &[
            "update",
            &bug,
            "--type",
            "task",
            "--status",
            "open",
            "--title",
            "Must roll back",
            "--transition-comment",
            "Old class cannot authorize",
            "--json",
        ],
        "VALIDATION_FAILED",
        None,
    );
    class_cli(
        &workspace,
        &[
            "update",
            &task,
            "--type",
            "bug",
            "--status",
            "open",
            "--transition-comment",
            "Prospective class approved",
        ],
    );
    let shown = class_cli(&workspace, &["show", &task]);
    assert_eq!(shown[0]["issue_type"], "bug");
    assert_eq!(shown[0]["status"], "open");
    class_cli(
        &workspace,
        &["update", &task, "--type", "task", "--status", "draft"],
    );
    prepare_class_gates(&workspace, &task);
    for ids in [[&bug, &task], [&task, &bug]] {
        assert_prerequisite_policy_refusal(
            &workspace,
            &[
                "update",
                ids[0],
                ids[1],
                "--status",
                "open",
                "--title",
                "Must roll back",
                "--transition-comment",
                "Mixed batch",
                "--json",
            ],
            "VALIDATION_FAILED",
            None,
        );
    }
    let before_bug = class_cli(&workspace, &["show", &bug]);
    class_cli(&workspace, &["update", &task, "--type", "bug"]);
    assert_eq!(class_cli(&workspace, &["show", &bug]), before_bug);
    class_cli(
        &workspace,
        &[
            "update",
            &task,
            &bug,
            "--status",
            "open",
            "--transition-comment",
            "Corrected batch",
            "--actor",
            "batch-router",
        ],
    );
    assert_corrected_class_batch(&workspace, &bug, &task);
}

fn assert_corrected_class_batch(workspace: &BrWorkspace, bug: &str, task: &str) {
    let storage = SqliteStorage::open(&workspace.root.join(".beads/beads.db")).unwrap();
    for (id, title, criteria) in [
        (bug, "Original bug", "- [ ] Deliver bug"),
        (task, "Original task", "- [ ] Deliver task"),
    ] {
        let issue = storage.get_issue(id).unwrap().unwrap();
        assert_eq!(issue.issue_type.as_str(), "bug");
        assert_eq!(issue.status.as_str(), "open");
        assert_eq!(issue.title, title);
        assert_eq!(issue.acceptance_criteria.as_deref(), Some(criteria));
        let events = storage.get_events(id, 0).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.actor == "batch-router"
                    && event.event_type == beads_rust::model::EventType::StatusChanged)
                .count(),
            1
        );
        assert_eq!(
            storage
                .get_comments(id)
                .unwrap()
                .iter()
                .filter(
                    |comment| comment.body == "Corrected batch" && comment.author == "batch-router"
                )
                .count(),
            1
        );
    }
    drop(storage);
    let _ = prerequisite_database_state(workspace);
}

#[test]
fn e2e_class_transitions_preserve_required_fields_gates_capacity_claim_and_close() {
    let workspace = class_transition_workspace(1);
    let bug = class_draft(&workspace, "Guarded bug", Some("bug"), "");
    prepare_class_gates(&workspace, &bug);
    assert_class_entry_guards(&workspace, &bug);
    let occupant = class_draft(&workspace, "Occupied slot", Some("bug"), "- [x] Ready");
    prepare_class_gates(&workspace, &occupant);
    class_cli(
        &workspace,
        &[
            "update",
            &occupant,
            "--status",
            "open",
            "--transition-comment",
            "First admission",
        ],
    );
    assert_prerequisite_policy_refusal(
        &workspace,
        &[
            "update",
            &bug,
            "--status",
            "open",
            "--transition-comment",
            "Capacity applies",
            "--force",
            "--json",
        ],
        "WORKFLOW_CAPACITY_EXCEEDED",
        None,
    );
    class_cli(&workspace, &["update", &occupant, "--status", "draft"]);
    class_cli(
        &workspace,
        &[
            "update",
            &bug,
            "--status",
            "open",
            "--transition-comment",
            "All guards satisfied",
        ],
    );
    assert_class_claim_and_close_guards(&workspace, &bug, &occupant);
}

fn assert_class_entry_guards(workspace: &BrWorkspace, bug: &str) {
    assert_prerequisite_policy_refusal(
        workspace,
        &[
            "update",
            bug,
            "--status",
            "open",
            "--transition-comment",
            "Still needs criteria",
            "--json",
        ],
        "POLICY_VIOLATION",
        Some("transition_acceptance_criteria_missing"),
    );
    class_cli(
        workspace,
        &["update", bug, "--acceptance-criteria", "- [ ] Deliver fix"],
    );
    class_cli(
        workspace,
        &[
            "comments",
            "add",
            bug,
            "--message",
            "Earlier discussion cannot authorize this transition",
        ],
    );
    assert_prerequisite_policy_refusal(
        workspace,
        &["update", bug, "--status", "open", "--json"],
        "POLICY_VIOLATION",
        Some("transition_comment_missing"),
    );
    for gate in ["ci_green", "security_review"] {
        class_gate(workspace, bug, gate, "fail");
        assert_prerequisite_policy_refusal(
            workspace,
            &[
                "update",
                bug,
                "--status",
                "open",
                "--transition-comment",
                "Gate must pass",
                "--force",
                "--json",
            ],
            "POLICY_VIOLATION",
            Some(&format!("gate_{gate}")),
        );
        class_gate(workspace, bug, gate, "pass");
    }
}

fn assert_class_claim_and_close_guards(workspace: &BrWorkspace, bug: &str, blocker: &str) {
    class_cli(workspace, &["dep", "add", bug, blocker]);
    assert_prerequisite_policy_refusal(
        workspace,
        &[
            "update",
            bug,
            "--claim",
            "--actor",
            "class-claimant",
            "--json",
        ],
        "VALIDATION_FAILED",
        None,
    );
    class_cli(workspace, &["dep", "remove", bug, blocker]);
    class_cli(workspace, &["update", bug, "--assignee", "existing-owner"]);
    assert_prerequisite_policy_refusal(
        workspace,
        &[
            "update",
            bug,
            "--claim",
            "--actor",
            "class-claimant",
            "--json",
        ],
        "CLAIM_CONFLICT",
        None,
    );
    class_cli(workspace, &["update", bug, "--status", "in_progress"]);
    class_cli(workspace, &["update", bug, "--status", "review"]);
    assert_prerequisite_policy_refusal(
        workspace,
        &["close", bug, "--force", "--json"],
        "POLICY_VIOLATION",
        Some("acceptance_criteria_unchecked"),
    );
    class_cli(workspace, &["update", bug, "--check-acceptance", "1"]);
    class_cli(workspace, &["close", bug]);
    assert_eq!(class_cli(workspace, &["show", bug])[0]["status"], "closed");
}

#[test]
fn e2e_workflow_capacity_rejection_is_structured_and_atomic() {
    let _log = common::test_log("e2e_workflow_capacity_rejection_is_structured_and_atomic");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "capacity_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let active = run_br(
        &workspace,
        ["create", "Already active"],
        "capacity_create_active",
    );
    assert!(active.status.success(), "create failed: {}", active.stderr);
    let active_id = parse_created_id(&active.stdout);
    let activate = run_br(
        &workspace,
        ["update", &active_id, "--status", "in_progress"],
        "capacity_activate",
    );
    assert!(
        activate.status.success(),
        "initial activation failed: {}",
        activate.stderr
    );

    let candidate = run_br(
        &workspace,
        ["create", "Candidate"],
        "capacity_create_candidate",
    );
    assert!(
        candidate.status.success(),
        "candidate create failed: {}",
        candidate.stderr
    );
    let candidate_id = parse_created_id(&candidate.stdout);

    fs::write(
        workspace.root.join(".beads").join("policy.yaml"),
        r"
workflow:
  statuses: [open, in_progress, closed]
  capacity:
    statuses:
      in_progress:
        hard: 1
",
    )
    .expect("write capacity policy");

    let rejected = run_br(
        &workspace,
        [
            "update",
            &candidate_id,
            "--status",
            "in_progress",
            "--title",
            "must not commit",
            "--json",
        ],
        "capacity_reject",
    );
    assert!(!rejected.status.success(), "capacity update must fail");
    assert_eq!(rejected.status.code(), Some(4));
    // Global JSON errors use the same clean stdout channel as successful JSON
    // output (#336); diagnostics remain isolated on stderr.
    let json = parse_error_json(&rejected.stdout).expect("structured capacity error");
    assert!(verify_error_structure(&json));
    let error = &json["error"];
    assert_eq!(error["code"], "WORKFLOW_CAPACITY_EXCEEDED");
    assert_eq!(error["retryable"], true);
    assert_eq!(error["context"]["issue_id"], candidate_id);
    assert_eq!(error["context"]["from_status"], "open");
    assert_eq!(error["context"]["to_status"], "in_progress");
    assert_eq!(error["context"]["capacity_kind"], "status");
    assert_eq!(error["context"]["current"], 1);
    assert_eq!(error["context"]["prospective"], 2);
    assert_eq!(error["context"]["hard_limit"], 1);

    let show = run_br(
        &workspace,
        ["show", &candidate_id, "--json"],
        "capacity_show_unchanged",
    );
    assert!(show.status.success(), "show failed: {}", show.stderr);
    let shown: Value =
        serde_json::from_str(&extract_json_payload(&show.stdout)).expect("show json");
    assert_eq!(shown[0]["status"], "open");
    assert_eq!(shown[0]["title"], "Candidate");
}

#[test]
fn e2e_workflow_capacity_batch_rejection_rolls_back_every_issue() {
    let _log = common::test_log("e2e_workflow_capacity_batch_rejection_rolls_back_every_issue");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "capacity_batch_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let active_id = create_issue_with_description(
        &workspace,
        "Already active",
        None,
        None,
        "capacity_batch_active",
    );
    let activate = run_br(
        &workspace,
        ["update", &active_id, "--status", "in_progress"],
        "capacity_batch_activate",
    );
    assert!(
        activate.status.success(),
        "activate failed: {}",
        activate.stderr
    );

    let first_id = create_issue_with_description(
        &workspace,
        "First candidate",
        None,
        None,
        "capacity_batch_first",
    );
    let second_id = create_issue_with_description(
        &workspace,
        "Second candidate",
        None,
        None,
        "capacity_batch_second",
    );
    fs::write(
        workspace.root.join(".beads").join("policy.yaml"),
        r"
workflow:
  statuses: [open, in_progress, closed]
  capacity:
    statuses:
      in_progress:
        hard: 2
",
    )
    .expect("write capacity policy");

    let rejected = run_br(
        &workspace,
        [
            "update",
            &first_id,
            &second_id,
            "--status",
            "in_progress",
            "--title",
            "must not commit",
            "--json",
        ],
        "capacity_batch_reject",
    );
    assert!(!rejected.status.success(), "batch must fail");
    assert_eq!(rejected.status.code(), Some(4));
    let json = parse_error_json(&rejected.stdout).expect("structured capacity error");
    assert_eq!(json["error"]["code"], "WORKFLOW_CAPACITY_EXCEEDED");
    assert_eq!(json["error"]["context"]["current"], 1);
    assert_eq!(json["error"]["context"]["prospective"], 3);
    assert_eq!(json["error"]["context"]["hard_limit"], 2);

    for (id, expected_title, label) in [
        (&first_id, "First candidate", "capacity_batch_show_first"),
        (&second_id, "Second candidate", "capacity_batch_show_second"),
    ] {
        let show = run_br(&workspace, ["show", id, "--json"], label);
        assert!(show.status.success(), "show failed: {}", show.stderr);
        let shown: Value =
            serde_json::from_str(&extract_json_payload(&show.stdout)).expect("show json");
        assert_eq!(shown[0]["status"], "open");
        assert_eq!(shown[0]["title"], expected_title);
    }
}

#[test]
fn e2e_workflow_capacity_soft_limit_emits_structured_batch_warning() {
    let _log = common::test_log("e2e_workflow_capacity_soft_limit_emits_structured_batch_warning");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "capacity_soft_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);
    let first_id = create_issue_with_description(
        &workspace,
        "First soft candidate",
        None,
        None,
        "capacity_soft_first",
    );
    let second_id = create_issue_with_description(
        &workspace,
        "Second soft candidate",
        None,
        None,
        "capacity_soft_second",
    );
    fs::write(
        workspace.root.join(".beads").join("policy.yaml"),
        r"
workflow:
  statuses: [open, in_progress, closed]
  capacity:
    statuses:
      in_progress:
        soft: 2
        hard: 3
",
    )
    .expect("write capacity policy");

    let updated = run_br(
        &workspace,
        [
            "update",
            &first_id,
            &second_id,
            "--status",
            "in_progress",
            "--json",
        ],
        "capacity_soft_update",
    );
    assert!(
        updated.status.success(),
        "update failed: {}",
        updated.stderr
    );
    let payload: Value = serde_json::from_str(&extract_json_payload(&updated.stdout))
        .expect("capacity warning json");
    assert_eq!(payload["updated"].as_array().map(Vec::len), Some(2));
    let warnings = payload["warnings"].as_array().expect("warnings array");
    assert_eq!(warnings.len(), 1);
    let warning = &warnings[0];
    assert_eq!(warning["issue_id"], first_id);
    assert_eq!(warning["from_status"], "open");
    assert_eq!(warning["to_status"], "in_progress");
    assert_eq!(warning["capacity_kind"], "status");
    assert_eq!(warning["capacity_name"], "in_progress");
    assert_eq!(warning["scope"], "repository");
    assert_eq!(warning["counting_mode"], "all");
    assert_eq!(warning["current"], 0);
    assert_eq!(warning["prospective"], 2);
    assert_eq!(warning["soft_limit"], 2);
    assert_eq!(warning["hard_limit"], 3);
    assert_eq!(
        warning["policy_path"],
        "workflow.capacity.statuses.in_progress"
    );
}

#[test]
fn e2e_workflow_capacity_create_preserves_legacy_shape_until_warning_exists() {
    let _log = common::test_log(
        "e2e_workflow_capacity_create_preserves_legacy_shape_until_warning_exists",
    );
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "capacity_create_shape_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);
    fs::write(
        workspace.root.join(".beads").join("policy.yaml"),
        r"
workflow:
  statuses: [open, closed]
  capacity:
    statuses:
      open:
        soft: 2
        hard: 3
",
    )
    .expect("write capacity policy");

    let first = run_br(
        &workspace,
        ["create", "Below soft limit", "--json"],
        "capacity_create_below_soft",
    );
    assert!(
        first.status.success(),
        "first create failed: {}",
        first.stderr
    );
    let first_payload: Value =
        serde_json::from_str(&extract_json_payload(&first.stdout)).expect("first create json");
    assert!(
        first_payload["id"].is_string(),
        "below the soft limit, create must retain its legacy direct-issue shape: {}",
        first.stdout
    );
    assert!(first_payload.get("created").is_none());
    assert!(first_payload.get("warnings").is_none());

    let second = run_br(
        &workspace,
        ["create", "Reaches soft limit", "--json"],
        "capacity_create_at_soft",
    );
    assert!(
        second.status.success(),
        "second create failed: {}",
        second.stderr
    );
    let second_payload: Value =
        serde_json::from_str(&extract_json_payload(&second.stdout)).expect("second create json");
    assert!(second_payload["created"]["id"].is_string());
    let warnings = second_payload["warnings"]
        .as_array()
        .expect("create warnings array");
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["from_status"], Value::Null);
    assert_eq!(warnings[0]["to_status"], "open");
    assert_eq!(warnings[0]["current"], 1);
    assert_eq!(warnings[0]["prospective"], 2);
    assert_eq!(warnings[0]["soft_limit"], 2);
    assert!(
        !second
            .stderr
            .contains("has reached or exceeded its soft limit"),
        "JSON mode must carry capacity evidence structurally rather than duplicate a human warning on stderr: {}",
        second.stderr
    );
}

#[test]
fn e2e_workflow_capacity_leaf_work_excludes_aggregate_parents_and_reports_rollup() {
    // GitHub #384 phase 3, end to end: an epic -> parent -> child chain
    // occupies one leaf_work slot, not three, and `br show` reports the
    // parent's derived rollup without mutating its explicit status.
    let _log = common::test_log(
        "e2e_workflow_capacity_leaf_work_excludes_aggregate_parents_and_reports_rollup",
    );
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "capacity_leaf_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let epic_id =
        create_issue_with_description(&workspace, "Epic", Some("epic"), None, "capacity_leaf_epic");
    let parent_id =
        create_issue_with_description(&workspace, "Parent", None, None, "capacity_leaf_parent");
    let child_id =
        create_issue_with_description(&workspace, "Child", None, None, "capacity_leaf_child");
    let fresh_id =
        create_issue_with_description(&workspace, "Fresh", None, None, "capacity_leaf_fresh");

    for (child, parent, label) in [
        (&parent_id, &epic_id, "capacity_leaf_dep_parent"),
        (&child_id, &parent_id, "capacity_leaf_dep_child"),
    ] {
        let dep = run_br(
            &workspace,
            ["dep", "add", child, parent, "--type", "parent-child"],
            label,
        );
        assert!(dep.status.success(), "dep add failed: {}", dep.stderr);
    }

    // Activate the whole chain before the policy exists so the pre-existing
    // state is what hierarchy counting has to interpret.
    let activate = run_br(
        &workspace,
        [
            "update",
            &epic_id,
            &parent_id,
            &child_id,
            "--status",
            "in_progress",
        ],
        "capacity_leaf_activate",
    );
    assert!(
        activate.status.success(),
        "activate failed: {}",
        activate.stderr
    );

    fs::write(
        workspace.root.join(".beads").join("policy.yaml"),
        r"
workflow:
  statuses: [open, in_progress, closed]
  capacity:
    counting:
      hierarchy: leaf_work
    statuses:
      in_progress:
        hard: 1
",
    )
    .expect("write hierarchy capacity policy");

    let rejected = run_br(
        &workspace,
        ["update", &fresh_id, "--status", "in_progress", "--json"],
        "capacity_leaf_reject",
    );
    assert!(
        !rejected.status.success(),
        "admitting a fourth active issue must fail"
    );
    assert_eq!(rejected.status.code(), Some(4));
    let json = parse_error_json(&rejected.stdout).expect("structured capacity error");
    let error = &json["error"];
    assert_eq!(error["code"], "WORKFLOW_CAPACITY_EXCEEDED");
    assert_eq!(error["context"]["counting_mode"], "leaf_work");
    // Three issues are in_progress, but the epic and the parent are
    // aggregates: only the leaf counts.
    assert_eq!(error["context"]["current"], 1);
    assert_eq!(error["context"]["prospective"], 2);
    assert_eq!(error["context"]["aggregate_parents_excluded"], 2);

    // The rejected transition left no trace.
    let show_fresh = run_br(
        &workspace,
        ["show", &fresh_id, "--json"],
        "capacity_leaf_show_fresh",
    );
    let fresh: Value =
        serde_json::from_str(&extract_json_payload(&show_fresh.stdout)).expect("show fresh json");
    assert_eq!(fresh[0]["status"], "open");

    // The parent keeps its own status and gains a derived rollup.
    let show_parent = run_br(
        &workspace,
        ["show", &parent_id, "--json"],
        "capacity_leaf_show_parent",
    );
    let parent: Value =
        serde_json::from_str(&extract_json_payload(&show_parent.stdout)).expect("show parent json");
    assert_eq!(parent[0]["status"], "in_progress");
    assert_eq!(parent[0]["rollup"]["status"], "in_progress");
    assert_eq!(parent[0]["rollup"]["descendants"]["in_progress"], 1);

    // A childless leaf has no rollup key at all.
    let show_child = run_br(
        &workspace,
        ["show", &child_id, "--json"],
        "capacity_leaf_show_child",
    );
    let child: Value =
        serde_json::from_str(&extract_json_payload(&show_child.stdout)).expect("show child json");
    assert!(child[0].get("rollup").is_none());
}

#[test]
fn e2e_structured_error_issue_not_found() {
    let _log = common::test_log("e2e_structured_error_issue_not_found");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let result = run_br(
        &workspace,
        ["show", "bd-nonexistent", "--json"],
        "show_missing_json",
    );
    assert!(!result.status.success());
    assert_eq!(result.status.code(), Some(3), "exit code should be 3");

    let json = parse_error_json(&result.stdout).expect("should be valid JSON");
    assert!(verify_error_structure(&json), "missing required fields");

    let error = &json["error"];
    assert_eq!(error["code"], "ISSUE_NOT_FOUND");
    assert!(!error["retryable"].as_bool().unwrap());
    assert!(error["context"]["searched_id"].is_string());
    assert!(error["hint"].as_str().unwrap().contains("br list"));
}

#[test]
fn e2e_structured_error_cycle_detected() {
    let _log = common::test_log("e2e_structured_error_cycle_detected");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create_a = run_br(&workspace, ["create", "Issue A"], "create_a");
    assert!(create_a.status.success());
    let id_a = parse_created_id(&create_a.stdout);

    let create_b = run_br(&workspace, ["create", "Issue B"], "create_b");
    assert!(create_b.status.success());
    let id_b = parse_created_id(&create_b.stdout);

    // A depends on B
    let dep_add = run_br(&workspace, ["dep", "add", &id_a, &id_b], "dep_add");
    assert!(dep_add.status.success());

    // B depends on A - would create cycle
    let result = run_br(
        &workspace,
        ["dep", "add", &id_b, &id_a, "--json"],
        "dep_cycle_json",
    );
    assert!(!result.status.success());
    assert_eq!(result.status.code(), Some(5), "exit code should be 5");

    let json = parse_error_json(&result.stdout).expect("should be valid JSON");
    assert!(verify_error_structure(&json), "missing required fields");

    let error = &json["error"];
    assert_eq!(error["code"], "CYCLE_DETECTED");
    assert!(!error["retryable"].as_bool().unwrap());
    assert!(error["context"]["cycle_path"].is_string());
}

#[test]
fn e2e_structured_error_self_dependency() {
    let _log = common::test_log("e2e_structured_error_self_dependency");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create = run_br(&workspace, ["create", "Self dep issue"], "create");
    assert!(create.status.success());
    let id = parse_created_id(&create.stdout);

    let result = run_br(
        &workspace,
        ["dep", "add", &id, &id, "--json"],
        "dep_self_json",
    );
    assert!(!result.status.success());
    assert_eq!(result.status.code(), Some(5), "exit code should be 5");

    let json = parse_error_json(&result.stdout).expect("should be valid JSON");
    assert!(verify_error_structure(&json), "missing required fields");

    let error = &json["error"];
    assert_eq!(error["code"], "SELF_DEPENDENCY");
    assert!(!error["retryable"].as_bool().unwrap());
}

#[test]
fn e2e_structured_error_ambiguous_id() {
    let _log = common::test_log("e2e_structured_error_ambiguous_id");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let mut ids: Vec<String> = Vec::new();
    let mut attempt = 0;
    let mut ambiguous_prefix: Option<String> = None;

    // Create issues until we have ambiguous IDs
    while ambiguous_prefix.is_none() && attempt < 30 {
        let title = format!("Structured test {attempt}");
        let create = run_br(&workspace, ["create", &title], &format!("create_{attempt}"));
        assert!(create.status.success());
        let id = parse_created_id(&create.stdout);
        ids.push(id);

        // Check for prefix collisions in the hash, the last `-` segment
        // (workspace prefixes such as `br-workspace-test-x` contain `-`)
        for i in 0..ids.len() {
            for j in (i + 1)..ids.len() {
                let hash_i = ids[i].rsplit('-').next().unwrap_or("");
                let hash_j = ids[j].rsplit('-').next().unwrap_or("");
                if !hash_i.is_empty()
                    && !hash_j.is_empty()
                    && hash_i.chars().next() == hash_j.chars().next()
                {
                    let common_char = hash_i.chars().next().unwrap();
                    ambiguous_prefix = Some(common_char.to_string());
                    break;
                }
            }
            if ambiguous_prefix.is_some() {
                break;
            }
        }
        attempt += 1;
    }

    let prefix = ambiguous_prefix.expect("failed to create ambiguous IDs");

    let result = run_br(
        &workspace,
        ["show", &prefix, "--json"],
        "show_ambiguous_json",
    );
    assert!(!result.status.success());
    assert_eq!(result.status.code(), Some(3), "exit code should be 3");

    let json = parse_error_json(&result.stdout).expect("should be valid JSON");
    assert!(verify_error_structure(&json), "missing required fields");

    let error = &json["error"];
    assert_eq!(error["code"], "AMBIGUOUS_ID");
    assert!(error["retryable"].as_bool().unwrap());
    assert!(error["context"]["matches"].is_array());
}

#[test]
fn e2e_structured_error_jsonl_parse() {
    let _log = common::test_log("e2e_structured_error_jsonl_parse");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    // Create malformed JSONL
    let beads_dir = workspace.root.join(".beads");
    let issues_path = beads_dir.join("issues.jsonl");
    fs::write(&issues_path, "{ not valid json\n").expect("write bad jsonl");

    let result = run_br(
        &workspace,
        ["sync", "--import-only", "--json"],
        "import_bad_json",
    );
    assert!(!result.status.success());
    // JSONL parse errors should be exit code 6 (sync errors) or 7 (config)
    let exit_code = result.status.code().unwrap_or(0);
    assert!(
        exit_code == 6 || exit_code == 7,
        "unexpected exit code: {exit_code}"
    );

    // The error output should be valid JSON
    let json = parse_error_json(&result.stdout);
    if let Some(json) = json {
        assert!(verify_error_structure(&json), "missing required fields");
    }
    // Note: Some errors may not produce structured JSON yet - that's OK
}

#[test]
fn e2e_structured_error_conflict_markers() {
    let _log = common::test_log("e2e_structured_error_conflict_markers");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    // Create JSONL with conflict markers
    let beads_dir = workspace.root.join(".beads");
    let issues_path = beads_dir.join("issues.jsonl");
    fs::write(
        &issues_path,
        "<<<<<<< HEAD\n{\"id\":\"bd-abc\"}\n=======\n{\"id\":\"bd-def\"}\n>>>>>>> branch\n",
    )
    .expect("write conflict jsonl");

    let result = run_br(
        &workspace,
        ["sync", "--import-only", "--json"],
        "import_conflict_json",
    );
    assert!(!result.status.success());

    // Should detect conflict markers
    assert!(
        result.stdout.contains("conflict") || result.stdout.contains("CONFLICT"),
        "should detect conflict markers"
    );
}

#[test]
fn e2e_sync_flush_refuses_to_overwrite_conflict_markers() {
    let _log = common::test_log("e2e_sync_flush_refuses_to_overwrite_conflict_markers");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(
        &workspace,
        ["create", "Flush conflict seed", "--no-auto-flush"],
        "create_seed",
    );
    assert!(create.status.success(), "create failed: {}", create.stderr);
    let id = parse_created_id(&create.stdout);

    let first_flush = run_br(&workspace, ["sync", "--flush-only"], "first_flush");
    assert!(
        first_flush.status.success(),
        "initial flush failed: {}",
        first_flush.stderr
    );

    let issues_path = workspace.root.join(".beads").join("issues.jsonl");
    let original_jsonl = fs::read_to_string(&issues_path).expect("read initial jsonl");
    assert!(
        original_jsonl.contains("Flush conflict seed"),
        "initial flush should export the seed issue"
    );

    let update = run_br(
        &workspace,
        [
            "update",
            &id,
            "--title",
            "Dirty title that must not be flushed over conflict markers",
            "--no-auto-flush",
        ],
        "dirty_update",
    );
    assert!(update.status.success(), "update failed: {}", update.stderr);

    let conflicted_jsonl = format!(
        "<<<<<<< HEAD\n{}=======\n{}>>>>>>> feature-branch\n",
        original_jsonl, original_jsonl
    );
    fs::write(&issues_path, &conflicted_jsonl).expect("write conflicted jsonl");

    let refused_flush = run_br(
        &workspace,
        ["sync", "--flush-only", "--json"],
        "refused_flush",
    );
    assert!(
        !refused_flush.status.success(),
        "flush should fail while issues.jsonl contains merge conflict markers"
    );
    let exit_code = refused_flush.status.code().unwrap_or(0);
    assert!(
        exit_code == 6 || exit_code == 7,
        "conflict-marker flush refusal should be a sync/config error, got {exit_code}"
    );
    assert!(
        refused_flush.stdout.contains("conflict") || refused_flush.stdout.contains("CONFLICT"),
        "flush error should explain the unresolved conflict markers: {}",
        refused_flush.stdout
    );

    let after_refusal = fs::read_to_string(&issues_path).expect("read refused jsonl");
    assert_eq!(
        after_refusal, conflicted_jsonl,
        "flush refusal must leave the conflicted JSONL byte-for-byte untouched"
    );
    assert!(
        !after_refusal.contains("Dirty title that must not be flushed over conflict markers"),
        "dirty DB title must not be exported over unresolved JSONL conflict markers"
    );
}

#[test]
fn e2e_custom_type_accepted() {
    let _log = common::test_log("e2e_custom_type_accepted");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    // Custom types are accepted (not rejected as invalid)
    let result = run_br(
        &workspace,
        ["create", "Test issue", "--type", "custom_type", "--json"],
        "create_custom_type_json",
    );
    assert!(
        result.status.success(),
        "custom types should be accepted: {}",
        result.stderr
    );

    // Verify the custom type is stored correctly
    let json: serde_json::Value =
        serde_json::from_str(&result.stdout).expect("should be valid JSON");
    assert_eq!(
        json["issue_type"], "custom_type",
        "custom type should be preserved"
    );
}

#[test]
fn e2e_structured_error_invalid_priority() {
    let _log = common::test_log("e2e_structured_error_invalid_priority");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    // Test invalid priority (out of 0-4 range)
    let result = run_br(
        &workspace,
        ["create", "Test issue", "--priority", "10", "--json"],
        "create_invalid_priority_json",
    );
    assert!(!result.status.success());
    assert_eq!(result.status.code(), Some(4), "exit code should be 4");

    let json = parse_error_json(&result.stdout).expect("should be valid JSON");
    assert!(verify_error_structure(&json), "missing required fields");

    let error = &json["error"];
    assert_eq!(error["code"], "INVALID_PRIORITY");
    assert!(error["retryable"].as_bool().unwrap());
    let hint = error["hint"].as_str().unwrap();
    assert!(
        hint.contains('0') && hint.contains('4') || hint.contains("between"),
        "hint should mention valid priority range, got: {hint}"
    );
}

// === --no-color mode tests for stable snapshots ===

#[test]
fn e2e_error_text_mode_no_color() {
    let _log = common::test_log("e2e_error_text_mode_no_color");
    let workspace = BrWorkspace::new();

    // Test NOT_INITIALIZED error in no-color mode
    let result = run_br(&workspace, ["list", "--no-color"], "list_not_init_no_color");
    assert!(!result.status.success());

    // Output should not contain ANSI escape codes
    assert!(
        !result.stderr.contains("\x1b["),
        "stderr should not contain ANSI escape codes"
    );
    assert!(
        !result.stdout.contains("\x1b["),
        "stdout should not contain ANSI escape codes"
    );
}

#[test]
fn e2e_error_text_vs_json_parity() {
    let _log = common::test_log("e2e_error_text_vs_json_parity");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    // Same error in text mode
    let text_result = run_br(
        &workspace,
        ["show", "bd-nonexistent", "--no-color"],
        "show_missing_text",
    );
    assert!(!text_result.status.success());

    // Same error in JSON mode
    let json_result = run_br(
        &workspace,
        ["show", "bd-nonexistent", "--json"],
        "show_missing_json",
    );
    assert!(!json_result.status.success());

    // Both should have same exit code
    assert_eq!(
        text_result.status.code(),
        json_result.status.code(),
        "text and JSON mode should have same exit code"
    );

    // JSON mode should produce valid structured error
    let json = parse_error_json(&json_result.stdout).expect("JSON mode should produce valid JSON");
    assert!(
        verify_error_structure(&json),
        "JSON error should have required fields"
    );

    // Text mode output should contain error message (not JSON)
    assert!(
        text_result.stderr.contains("not found") || text_result.stderr.contains("No issue"),
        "text mode should contain human-readable error"
    );
}

#[test]
fn e2e_error_multiple_errors_same_exit_code() {
    let _log = common::test_log("e2e_error_multiple_errors_same_exit_code");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create = run_br(&workspace, ["create", "Test issue"], "create");
    assert!(create.status.success());
    let _id = parse_created_id(&create.stdout);

    // Validation errors should return exit code 4
    // Note: invalid type is NOT tested here because custom types are allowed
    let invalid_priority = run_br(
        &workspace,
        ["create", "Test", "--priority", "99", "--json"],
        "invalid_priority",
    );

    assert_eq!(
        invalid_priority.status.code(),
        Some(4),
        "invalid priority should be exit 4"
    );
}

#[test]
fn e2e_error_exit_code_categories() {
    let _log = common::test_log("e2e_error_exit_code_categories");
    let workspace = BrWorkspace::new();

    // Exit code 2: Database/initialization errors
    let not_init = run_br(&workspace, ["list", "--json"], "not_init");
    assert_eq!(
        not_init.status.code(),
        Some(2),
        "NOT_INITIALIZED should be exit 2"
    );

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    // Exit code 3: Issue errors
    let not_found = run_br(&workspace, ["show", "bd-missing", "--json"], "not_found");
    assert_eq!(
        not_found.status.code(),
        Some(3),
        "ISSUE_NOT_FOUND should be exit 3"
    );

    // Exit code 4: Validation errors (already tested above)

    // Exit code 5: Dependency errors
    let create = run_br(&workspace, ["create", "Self dep"], "create_self");
    assert!(create.status.success());
    let id = parse_created_id(&create.stdout);

    let self_dep = run_br(&workspace, ["dep", "add", &id, &id, "--json"], "self_dep");
    assert_eq!(
        self_dep.status.code(),
        Some(5),
        "SELF_DEPENDENCY should be exit 5"
    );
}

// === Additional Validation + Error Parity Tests ===

#[test]
fn e2e_structured_error_label_validation() {
    let _log = common::test_log("e2e_structured_error_label_validation");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create = run_br(&workspace, ["create", "Test issue"], "create");
    assert!(create.status.success());
    let id = parse_created_id(&create.stdout);

    // Test label with invalid characters (spaces not allowed)
    let result = run_br(
        &workspace,
        ["update", &id, "--add-label", "bad label", "--json"],
        "update_bad_label_json",
    );
    assert!(!result.status.success());
    assert_eq!(result.status.code(), Some(4), "exit code should be 4");

    let json = parse_error_json(&result.stdout).expect("should be valid JSON");
    assert!(verify_error_structure(&json), "missing required fields");

    let error = &json["error"];
    assert_eq!(error["code"], "VALIDATION_FAILED");
    assert!(error["retryable"].as_bool().unwrap());
    assert!(
        error["message"].as_str().unwrap().contains("label")
            || error["hint"].as_str().unwrap_or("").contains("label"),
        "error should mention label"
    );
}

#[test]
fn e2e_structured_error_label_too_long() {
    let _log = common::test_log("e2e_structured_error_label_too_long");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create = run_br(&workspace, ["create", "Test issue"], "create");
    assert!(create.status.success());
    let id = parse_created_id(&create.stdout);

    // Create a label that exceeds 50 characters
    let long_label = "a".repeat(60);
    let result = run_br(
        &workspace,
        ["update", &id, "--add-label", &long_label, "--json"],
        "update_long_label_json",
    );
    assert!(!result.status.success());
    assert_eq!(result.status.code(), Some(4), "exit code should be 4");

    let json = parse_error_json(&result.stdout).expect("should be valid JSON");
    assert!(verify_error_structure(&json), "missing required fields");

    let error = &json["error"];
    assert_eq!(error["code"], "VALIDATION_FAILED");
}

#[test]
fn e2e_structured_error_dependency_target_not_found() {
    let _log = common::test_log("e2e_structured_error_dependency_target_not_found");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create = run_br(&workspace, ["create", "Test issue"], "create");
    assert!(create.status.success());
    let id = parse_created_id(&create.stdout);

    // Try to add dependency on non-existent issue
    // The implementation returns ISSUE_NOT_FOUND for missing dependency targets
    let result = run_br(
        &workspace,
        ["dep", "add", &id, "bd-nonexistent", "--json"],
        "dep_missing_target_json",
    );
    assert!(!result.status.success());
    assert_eq!(
        result.status.code(),
        Some(3),
        "exit code should be 3 (issue not found)"
    );

    let json = parse_error_json(&result.stdout).expect("should be valid JSON");
    assert!(verify_error_structure(&json), "missing required fields");

    let error = &json["error"];
    // Returns ISSUE_NOT_FOUND since the target issue doesn't exist
    assert_eq!(error["code"], "ISSUE_NOT_FOUND");
    assert!(!error["retryable"].as_bool().unwrap());
    assert!(
        error["context"]["searched_id"]
            .as_str()
            .unwrap()
            .contains("nonexistent")
    );
}

#[test]
fn e2e_dependency_idempotent_duplicate() {
    let _log = common::test_log("e2e_dependency_idempotent_duplicate");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create_a = run_br(&workspace, ["create", "Issue A"], "create_a");
    assert!(create_a.status.success());
    let id_a = parse_created_id(&create_a.stdout);

    let create_b = run_br(&workspace, ["create", "Issue B"], "create_b");
    assert!(create_b.status.success());
    let id_b = parse_created_id(&create_b.stdout);

    // Add dependency first time - should succeed
    let dep_add = run_br(&workspace, ["dep", "add", &id_a, &id_b], "dep_add_first");
    assert!(dep_add.status.success());

    // Add same dependency again - should succeed (idempotent) with status "exists"
    let result = run_br(
        &workspace,
        ["dep", "add", &id_a, &id_b, "--json"],
        "dep_add_duplicate_json",
    );
    assert!(
        result.status.success(),
        "duplicate dependency should be idempotent"
    );

    // Parse output as success JSON (not error)
    let json: Value = serde_json::from_str(&result.stdout).expect("should be valid JSON");
    assert_eq!(
        json["status"].as_str().unwrap_or(""),
        "exists",
        "status should be 'exists'"
    );
    assert_eq!(
        json["action"].as_str().unwrap_or(""),
        "already_exists",
        "action should be 'already_exists'"
    );
}

#[test]
fn e2e_dependency_metadata_flag_persists_to_jsonl() {
    let _log = common::test_log("e2e_dependency_metadata_flag_persists_to_jsonl");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create_a = run_br(&workspace, ["create", "Issue A"], "create_a");
    assert!(create_a.status.success());
    let id_a = parse_created_id(&create_a.stdout);

    let create_b = run_br(&workspace, ["create", "Issue B"], "create_b");
    assert!(create_b.status.success());
    let id_b = parse_created_id(&create_b.stdout);

    let dep_add = run_br(
        &workspace,
        [
            "dep",
            "add",
            &id_a,
            &id_b,
            "--metadata",
            r#"{"source":"cli","reason":"gate"}"#,
        ],
        "dep_add_metadata",
    );
    assert!(
        dep_add.status.success(),
        "dep add failed: {}",
        dep_add.stderr
    );

    let sync = run_br(&workspace, ["sync", "--flush-only"], "sync_flush");
    assert!(sync.status.success(), "sync failed: {}", sync.stderr);

    let jsonl_path = workspace.root.join(".beads").join("issues.jsonl");
    let contents = fs::read_to_string(&jsonl_path).expect("read issues jsonl");
    let issue = contents
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("valid issue json"))
        .find(|value| value["id"] == id_a)
        .expect("issue A exported");

    let deps = issue["dependencies"]
        .as_array()
        .expect("dependencies array");
    assert_eq!(deps.len(), 1);
    assert_eq!(deps[0]["depends_on_id"], id_b);
    assert_eq!(deps[0]["metadata"], r#"{"source":"cli","reason":"gate"}"#);
}

#[test]
fn e2e_dependency_remove_json_reports_removed_type() {
    let _log = common::test_log("e2e_dependency_remove_json_reports_removed_type");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create_a = run_br(&workspace, ["create", "Issue A"], "create_a");
    assert!(create_a.status.success());
    let id_a = parse_created_id(&create_a.stdout);

    let create_b = run_br(&workspace, ["create", "Issue B"], "create_b");
    assert!(create_b.status.success());
    let id_b = parse_created_id(&create_b.stdout);

    let dep_add = run_br(
        &workspace,
        ["dep", "add", &id_a, &id_b, "--type", "waits-for"],
        "dep_add_waits_for",
    );
    assert!(
        dep_add.status.success(),
        "dep add failed: {}",
        dep_add.stderr
    );

    let result = run_br(
        &workspace,
        ["dep", "remove", &id_a, &id_b, "--json"],
        "dep_remove_json",
    );
    assert!(
        result.status.success(),
        "dep remove failed: {}",
        result.stderr
    );

    let json: Value = serde_json::from_str(&result.stdout).expect("should be valid JSON");
    assert_eq!(json["status"], "ok");
    assert_eq!(json["action"], "removed");
    assert_eq!(json["type"], "waits-for");
}

#[test]
fn e2e_delete_with_dependents_preview() {
    let _log = common::test_log("e2e_delete_with_dependents_preview");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create_a = run_br(&workspace, ["create", "Issue A"], "create_a");
    assert!(create_a.status.success());
    let id_a = parse_created_id(&create_a.stdout);

    let create_b = run_br(&workspace, ["create", "Issue B"], "create_b");
    assert!(create_b.status.success());
    let id_b = parse_created_id(&create_b.stdout);

    // B depends on A
    let dep_add = run_br(&workspace, ["dep", "add", &id_b, &id_a], "dep_add");
    assert!(dep_add.status.success());

    // Delete A (which has B as dependent) - shows preview mode warning
    // The command exits 0 (preview mode) but warns about dependents
    let result = run_br(&workspace, ["delete", &id_a], "delete_with_deps");
    assert!(
        result.status.success(),
        "delete with dependents should show preview"
    );
    assert!(
        result.stdout.contains("depend on") || result.stdout.contains("dependents"),
        "should mention dependents in output"
    );
    assert!(
        result.stdout.contains("--force") || result.stdout.contains("--cascade"),
        "should suggest force or cascade options"
    );

    // Issue should still exist after preview
    let show = run_br(&workspace, ["show", &id_a], "show_after_preview");
    assert!(
        show.status.success(),
        "issue should still exist after preview"
    );
}

#[test]
fn e2e_delete_json_sorts_deleted_ids() {
    let _log = common::test_log("e2e_delete_json_sorts_deleted_ids");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create_a = run_br(&workspace, ["create", "Delete A"], "create_delete_a");
    assert!(create_a.status.success());
    let id_a = parse_created_id(&create_a.stdout);

    let create_b = run_br(&workspace, ["create", "Delete B"], "create_delete_b");
    assert!(create_b.status.success());
    let id_b = parse_created_id(&create_b.stdout);

    let result = run_br(
        &workspace,
        ["delete", &id_b, &id_a, "--json"],
        "delete_json_sorted_ids",
    );
    assert!(
        result.status.success(),
        "delete json failed: {}",
        result.stderr
    );

    let json: Value = serde_json::from_str(&result.stdout).expect("should be valid JSON");
    let deleted = json["deleted"].as_array().expect("deleted array");
    let deleted_ids: Vec<&str> = deleted
        .iter()
        .map(|value| value.as_str().expect("deleted id"))
        .collect();

    let mut expected = vec![id_a.as_str(), id_b.as_str()];
    expected.sort_unstable();
    assert_eq!(deleted_ids, expected);
    assert_eq!(json["deleted_count"], 2);
}

#[test]
fn e2e_delete_dry_run_sorts_requested_ids() {
    let _log = common::test_log("e2e_delete_dry_run_sorts_requested_ids");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create_a = run_br(&workspace, ["create", "Dry Run A"], "create_dry_run_a");
    assert!(create_a.status.success());
    let id_a = parse_created_id(&create_a.stdout);

    let create_b = run_br(&workspace, ["create", "Dry Run B"], "create_dry_run_b");
    assert!(create_b.status.success());
    let id_b = parse_created_id(&create_b.stdout);

    let result = run_br(
        &workspace,
        ["delete", &id_b, &id_a, "--dry-run"],
        "delete_dry_run_sorted_ids",
    );
    assert!(
        result.status.success(),
        "delete dry-run failed: {}",
        result.stderr
    );

    let listed_ids: Vec<&str> = result
        .stdout
        .lines()
        .filter_map(|line| line.strip_prefix("  - "))
        .filter_map(|line| line.split(':').next())
        .take(2)
        .collect();

    let mut expected = vec![id_a.as_str(), id_b.as_str()];
    expected.sort_unstable();
    assert_eq!(listed_ids, expected);
}

#[test]
fn e2e_delete_dry_run_json_returns_structured_preview() {
    let _log = common::test_log("e2e_delete_dry_run_json_returns_structured_preview");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create_a = run_br(
        &workspace,
        ["create", "Dry Run JSON A"],
        "create_dry_run_json_a",
    );
    assert!(create_a.status.success());
    let id_a = parse_created_id(&create_a.stdout);

    let create_b = run_br(
        &workspace,
        ["create", "Dry Run JSON B"],
        "create_dry_run_json_b",
    );
    assert!(create_b.status.success());
    let id_b = parse_created_id(&create_b.stdout);

    let result = run_br(
        &workspace,
        ["delete", &id_b, &id_a, "--dry-run", "--json"],
        "delete_dry_run_json",
    );
    assert!(
        result.status.success(),
        "delete dry-run --json failed: {}",
        result.stderr
    );

    let payload = extract_json_payload(&result.stdout);
    let json: Value = serde_json::from_str(&payload).expect("delete dry-run preview json");
    assert_eq!(json["preview"], true);
    let ids = json["would_delete"].as_array().expect("would_delete array");
    let mut expected = vec![id_a.as_str(), id_b.as_str()];
    expected.sort_unstable();
    let actual: Vec<&str> = ids
        .iter()
        .map(|value| value.as_str().expect("preview delete id"))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn e2e_delete_with_dependents_json_returns_structured_preview() {
    let _log = common::test_log("e2e_delete_with_dependents_json_returns_structured_preview");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create_a = run_br(&workspace, ["create", "Issue A"], "create_a_json_preview");
    assert!(create_a.status.success());
    let id_a = parse_created_id(&create_a.stdout);

    let create_b = run_br(&workspace, ["create", "Issue B"], "create_b_json_preview");
    assert!(create_b.status.success());
    let id_b = parse_created_id(&create_b.stdout);

    let dep_add = run_br(
        &workspace,
        ["dep", "add", &id_b, &id_a],
        "dep_add_json_preview",
    );
    assert!(dep_add.status.success());

    let result = run_br(
        &workspace,
        ["delete", &id_a, "--json"],
        "delete_with_dependents_json_preview",
    );
    assert!(
        result.status.success(),
        "delete with dependents --json should return preview: {}",
        result.stderr
    );

    let payload = extract_json_payload(&result.stdout);
    let json: Value = serde_json::from_str(&payload).expect("delete dependent preview json");
    assert_eq!(json["preview"], true);
    assert_eq!(json["would_delete"][0], id_a);
    let blocked = json["blocked_dependents"]
        .as_array()
        .expect("blocked_dependents array");
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0], id_b);
}

#[test]
fn e2e_delete_ignores_non_blocking_related_dependencies() {
    let _log = common::test_log("e2e_delete_ignores_non_blocking_related_dependencies");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create_anchor = run_br(&workspace, ["create", "Anchor"], "create_anchor");
    assert!(create_anchor.status.success());
    let anchor_id = parse_created_id(&create_anchor.stdout);

    let create_related = run_br(&workspace, ["create", "Related"], "create_related");
    assert!(create_related.status.success());
    let related_id = parse_created_id(&create_related.stdout);

    let dep_add = run_br(
        &workspace,
        ["dep", "add", &related_id, &anchor_id, "--type", "related"],
        "dep_add_related",
    );
    assert!(
        dep_add.status.success(),
        "dep add failed: {}",
        dep_add.stderr
    );

    let delete = run_br(
        &workspace,
        ["delete", &anchor_id, "--json"],
        "delete_related_edge_json",
    );
    assert!(delete.status.success(), "delete failed: {}", delete.stderr);

    let payload = extract_json_payload(&delete.stdout);
    let json: Value = serde_json::from_str(&payload).expect("delete json");
    assert_eq!(json["deleted_count"], 1);
    assert_eq!(json["deleted"][0], anchor_id);
    assert!(
        json.get("preview").is_none(),
        "non-blocking related edges should not trigger preview: {json}"
    );
}

#[test]
fn e2e_delete_child_with_parent_child_dependency_previews_parent() {
    let _log = common::test_log("e2e_delete_child_with_parent_child_dependency_previews_parent");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create_parent = run_br(&workspace, ["create", "Parent"], "create_parent");
    assert!(create_parent.status.success());
    let parent_id = parse_created_id(&create_parent.stdout);

    let create_child = run_br(&workspace, ["create", "Child"], "create_child");
    assert!(create_child.status.success());
    let child_id = parse_created_id(&create_child.stdout);

    let dep_add = run_br(
        &workspace,
        [
            "dep",
            "add",
            &child_id,
            &parent_id,
            "--type",
            "parent-child",
        ],
        "dep_add_parent_child",
    );
    assert!(
        dep_add.status.success(),
        "dep add failed: {}",
        dep_add.stderr
    );

    let delete = run_br(
        &workspace,
        ["delete", &child_id, "--json"],
        "delete_child_parent_child_json",
    );
    assert!(
        delete.status.success(),
        "delete should return preview json: {}",
        delete.stderr
    );

    let payload = extract_json_payload(&delete.stdout);
    let json: Value = serde_json::from_str(&payload).expect("delete preview json");
    assert_eq!(json["preview"], true);
    assert_eq!(json["would_delete"][0], child_id);
    let blocked = json["blocked_dependents"]
        .as_array()
        .expect("blocked_dependents array");
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0], parent_id);
}

#[test]
fn e2e_delete_hard_json_reports_removed_labels_and_events() {
    let _log = common::test_log("e2e_delete_hard_json_reports_removed_labels_and_events");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create = run_br(
        &workspace,
        ["create", "Delete counters issue"],
        "create_delete_counters",
    );
    assert!(create.status.success());
    let issue_id = parse_created_id(&create.stdout);

    let label_add = run_br(
        &workspace,
        ["label", "add", &issue_id, "triage"],
        "label_add_delete_counters",
    );
    assert!(
        label_add.status.success(),
        "label add failed: {}",
        label_add.stderr
    );

    let delete = run_br(
        &workspace,
        ["delete", &issue_id, "--hard", "--json"],
        "delete_hard_counters_json",
    );
    assert!(delete.status.success(), "delete failed: {}", delete.stderr);

    let payload = extract_json_payload(&delete.stdout);
    let json: Value = serde_json::from_str(&payload).expect("delete hard json");
    assert_eq!(json["labels_removed"], 1);
    assert!(
        json["events_removed"].as_u64().unwrap_or(0) >= 2,
        "hard delete should report removed audit events: {json}"
    );
}

#[test]
fn e2e_validation_error_empty_label() {
    let _log = common::test_log("e2e_validation_error_empty_label");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create = run_br(&workspace, ["create", "Test issue"], "create");
    assert!(create.status.success());
    let id = parse_created_id(&create.stdout);

    // Empty label should fail validation
    let result = run_br(
        &workspace,
        ["update", &id, "--add-label", "", "--json"],
        "update_empty_label_json",
    );
    assert!(!result.status.success());
    assert_eq!(result.status.code(), Some(4), "exit code should be 4");
}

#[test]
fn e2e_validation_special_characters_in_label() {
    let _log = common::test_log("e2e_validation_special_characters_in_label");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create = run_br(&workspace, ["create", "Test issue"], "create");
    assert!(create.status.success());
    let id = parse_created_id(&create.stdout);

    // Valid labels (alphanumeric, hyphen, underscore, colon)
    let valid_labels = ["bug", "feat-1", "scope:subsystem", "test_case"];
    for label in valid_labels {
        let result = run_br(
            &workspace,
            ["update", &id, "--add-label", label],
            &format!("add_label_{}", label.replace(':', "_")),
        );
        assert!(
            result.status.success(),
            "label '{}' should be valid: {}",
            label,
            result.stderr
        );
    }

    // Create a new issue for testing invalid labels (to avoid label conflict)
    let create2 = run_br(&workspace, ["create", "Test issue 2"], "create2");
    assert!(create2.status.success());
    let id2 = parse_created_id(&create2.stdout);

    // Invalid labels (special characters not allowed)
    let invalid_labels = ["@mention", "has/slash", "with.dot", "emoji🎉"];
    for label in invalid_labels {
        let result = run_br(
            &workspace,
            ["update", &id2, "--add-label", label, "--json"],
            &format!("add_invalid_label_{}", label.len()),
        );
        assert!(
            !result.status.success(),
            "label '{}' should be invalid",
            label
        );
    }
}

#[test]
fn e2e_error_text_json_parity_validation() {
    let _log = common::test_log("e2e_error_text_json_parity_validation");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success());

    let create = run_br(&workspace, ["create", "Test issue"], "create");
    assert!(create.status.success());
    let id = parse_created_id(&create.stdout);

    // Same validation error in text mode
    let text_result = run_br(
        &workspace,
        ["update", &id, "--add-label", "bad label", "--no-color"],
        "label_error_text",
    );
    assert!(!text_result.status.success());

    // Same validation error in JSON mode
    let json_result = run_br(
        &workspace,
        ["update", &id, "--add-label", "bad label", "--json"],
        "label_error_json",
    );
    assert!(!json_result.status.success());

    // Both should have same exit code
    assert_eq!(
        text_result.status.code(),
        json_result.status.code(),
        "text and JSON mode should have same exit code for validation errors"
    );

    // JSON mode should produce valid structured error
    let json = parse_error_json(&json_result.stdout).expect("JSON mode should produce valid JSON");
    assert!(
        verify_error_structure(&json),
        "JSON error should have required fields"
    );
}

#[test]
fn e2e_sync_merge_detects_conflict_markers_in_base_snapshot() {
    // Regression: `execute_merge` loads `beads.base.jsonl` via
    // `load_base_snapshot` *before* scanning the main JSONL for conflict
    // markers. If the base snapshot itself contained unresolved
    // `<<<<<<<` / `=======` / `>>>>>>>` regions (a rare but possible state
    // when a user commits the base snapshot against the default gitignore
    // and then hits a botched `git merge`), the merge would fail with a
    // cryptic "Invalid JSON in base snapshot at line 1" instead of the
    // helpful "merge conflict markers detected" diagnostic. The fix
    // scans the base snapshot for markers before attempting to parse.
    let _log = common::test_log("e2e_sync_merge_detects_conflict_markers_in_base_snapshot");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let create = run_br(&workspace, ["create", "Seed"], "create");
    assert!(create.status.success(), "create failed: {}", create.stderr);

    // First flush so the JSONL is valid and the main sync path won't
    // short-circuit before the merge code runs.
    let flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush");
    assert!(flush.status.success(), "flush failed: {}", flush.stderr);

    // Build a base snapshot that contains merge-conflict markers as if a
    // user committed `beads.base.jsonl` and then hit a botched `git merge`.
    let jsonl_path = workspace.root.join(".beads").join("issues.jsonl");
    let clean = fs::read_to_string(&jsonl_path).expect("read jsonl");
    let base_path = workspace.root.join(".beads").join("beads.base.jsonl");
    let conflicted = format!("<<<<<<< HEAD\n{clean}=======\n{clean}>>>>>>> branch\n");
    fs::write(&base_path, &conflicted).expect("write conflicted base snapshot");

    // Merge must refuse with a conflict-markers diagnostic instead of a
    // generic "Invalid JSON in base snapshot" parse error.
    let merge = run_br(&workspace, ["sync", "--merge"], "sync_merge");
    assert!(
        !merge.status.success(),
        "merge should fail when base snapshot contains conflict markers: stdout={} stderr={}",
        merge.stdout,
        merge.stderr
    );
    let lower = merge.stderr.to_lowercase();
    assert!(
        lower.contains("conflict") || lower.contains("marker"),
        "merge error should mention conflict markers, got stderr: {}",
        merge.stderr
    );
    assert!(
        !lower.contains("invalid json in base snapshot"),
        "merge error should surface the conflict-markers diagnostic rather than the generic JSON parse failure, got stderr: {}",
        merge.stderr
    );
}

/// #336: In `--json` mode, the structured error envelope must go to STDOUT
/// (where success JSON already goes) so robot callers read ONE clean,
/// parseable stream. Tracing/log lines belong on stderr and must not be
/// interleaved into the stdout JSON. Human mode keeps errors on stderr.
#[test]
fn e2e_json_failure_emits_parseable_json_on_stdout() {
    let _log = common::test_log("e2e_json_failure_emits_parseable_json_on_stdout");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    // A failing command in --json mode: showing a non-existent issue.
    let show = run_br(
        &workspace,
        ["show", "bd-doesnotexist", "--json"],
        "show_missing_json",
    );
    assert!(
        !show.status.success(),
        "showing a missing issue should fail: stdout={} stderr={}",
        show.stdout,
        show.stderr
    );

    // The structured error envelope must be on STDOUT and fully parseable.
    assert!(
        !show.stdout.trim().is_empty(),
        "json-mode error must be emitted on stdout, got empty stdout (stderr={})",
        show.stderr
    );
    let payload = extract_json_payload(&show.stdout);
    let value: Value = serde_json::from_str(&payload).unwrap_or_else(|e| {
        panic!(
            "json-mode error stdout must be parseable JSON: {e}\nstdout={}\nstderr={}",
            show.stdout, show.stderr
        )
    });
    // Sanity-check the structured envelope shape.
    assert!(
        value.get("error").is_some()
            || value.get("code").is_some()
            || value.get("message").is_some(),
        "json error envelope should carry an error/code/message field, got: {value}"
    );

    // The HUMAN-mode counterpart keeps the error on stderr (stdout stays clean).
    let human = run_br(
        &workspace,
        ["show", "bd-doesnotexist"],
        "show_missing_human",
    );
    assert!(!human.status.success());
    assert!(
        serde_json::from_str::<Value>(human.stdout.trim()).is_err(),
        "human mode must not emit JSON on stdout, got: {}",
        human.stdout
    );
    assert!(
        !human.stderr.trim().is_empty(),
        "human-mode error should be on stderr"
    );
}

#[test]
fn e2e_sync_rebuild_accepts_legacy_prefixed_ids_without_renaming() {
    // Regression for GitHub #440: on a migrated workspace whose issues.jsonl
    // mixes legacy `<project>-<n>` ids with `bd-*` ids, ANY path that
    // re-ingests the workspace's own sidecar (automatic post-write recovery,
    // `br sync --import-only --rebuild`) used to fail with
    // "Prefix mismatch at line N: expected 'bd', found issue '<legacy id>'",
    // blocking every CLI write path. The configured prefix is the default for
    // NEW ids, not a project-wide invariant: recovery must round-trip mixed
    // prefixes untouched, exactly like auto-import and reconcile already do.
    let _log = common::test_log("e2e_sync_rebuild_accepts_legacy_prefixed_ids_without_renaming");
    let workspace = BrWorkspace::new();

    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);

    let legacy_seed = run_br(&workspace, ["create", "Legacy seed"], "create_legacy");
    assert!(
        legacy_seed.status.success(),
        "create failed: {}",
        legacy_seed.stderr
    );
    let original_id = parse_created_id(&legacy_seed.stdout);

    let native = run_br(&workspace, ["create", "Native seed"], "create_native");
    assert!(native.status.success(), "create failed: {}", native.stderr);
    let native_id = parse_created_id(&native.stdout);

    let flush = run_br(&workspace, ["sync", "--flush-only"], "sync_flush");
    assert!(
        flush.status.success(),
        "sync flush failed: {}",
        flush.stderr
    );

    // Simulate the migrated workspace: rewrite one issue's id in the sidecar
    // to a legacy project-scoped prefix that does not match the configured
    // `bd` prefix.
    let legacy_id = "midas_edge-0077";
    let issues_path = workspace.root.join(".beads").join("issues.jsonl");
    let jsonl = fs::read_to_string(&issues_path).expect("read issues jsonl");
    assert!(
        jsonl.contains(&original_id),
        "flushed JSONL should contain the created id"
    );
    fs::write(&issues_path, jsonl.replace(&original_id, legacy_id)).expect("rewrite jsonl");

    // Delegated rebuild runs the exact same repair path automatic post-write
    // recovery uses (`recover_database_from_jsonl`).
    let rebuild = run_br(
        &workspace,
        [
            "sync",
            "--import-only",
            "--rebuild",
            "--json",
            "--no-auto-import",
            "--no-auto-flush",
        ],
        "sync_rebuild_legacy_prefix",
    );
    assert!(
        rebuild.status.success(),
        "rebuild over a mixed-prefix JSONL must succeed without renaming: stdout={} stderr={}",
        rebuild.stdout,
        rebuild.stderr
    );

    // The legacy id must survive verbatim (no rename), alongside the native id.
    let show_legacy = run_br(&workspace, ["show", legacy_id, "--json"], "show_legacy");
    assert!(
        show_legacy.status.success(),
        "legacy-prefixed issue must be queryable after rebuild: {}",
        show_legacy.stderr
    );
    let payload = extract_json_payload(&show_legacy.stdout);
    let value: Value = serde_json::from_str(&payload).expect("parse show json");
    let record = if value.is_array() {
        value
            .as_array()
            .and_then(|entries| entries.first())
            .cloned()
            .expect("show payload should contain the issue")
    } else {
        value
    };
    assert_eq!(
        record.get("id").and_then(Value::as_str),
        Some(legacy_id),
        "legacy id must round-trip unchanged through recovery"
    );

    let show_native = run_br(&workspace, ["show", &native_id, "--json"], "show_native");
    assert!(
        show_native.status.success(),
        "native-prefixed issue must survive the rebuild: {}",
        show_native.stderr
    );

    // And a subsequent write on the mixed-prefix workspace must work.
    let comment = run_br(
        &workspace,
        ["comments", "add", legacy_id, "still writable"],
        "comment_after_rebuild",
    );
    assert!(
        comment.status.success(),
        "writes must work on a mixed-prefix workspace: {}",
        comment.stderr
    );
}

/// Every `--flag` a hint names must exist in that command's `--help`, so a
/// hint never sends an agent to a flag that does not exist.
fn assert_hint_flags_exist(workspace: &BrWorkspace, command: &[&str], hint: &str, label: &str) {
    let mut args: Vec<&str> = command.to_vec();
    args.push("--help");
    let help = run_br(workspace, args, label);
    assert!(
        help.status.success(),
        "{label}: --help failed: {}",
        help.stderr
    );
    for token in hint.split_whitespace() {
        let Some(flag) = token.strip_prefix("--") else {
            continue;
        };
        let flag = flag
            .split('=')
            .next()
            .unwrap_or(flag)
            .trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        assert!(
            help.stdout.contains(&format!("--{flag}")),
            "{label}: hint names --{flag} but `br {} --help` does not list it; hint: {hint}",
            command.join(" ")
        );
    }
}

fn error_payload(stdout: &str, label: &str) -> Value {
    let json =
        parse_error_json(stdout).unwrap_or_else(|| panic!("{label}: no JSON error: {stdout}"));
    assert!(
        verify_error_structure(&json),
        "{label}: missing fields: {json}"
    );
    json["error"].clone()
}

/// The mistakes README examples make easy to commit each get an actionable
/// hint in text and JSON mode, and every flag a hint names exists.
#[test]
#[allow(clippy::too_many_lines)]
fn e2e_docs_shaped_mistakes_have_actionable_hints() {
    let _log = common::test_log("e2e_docs_shaped_mistakes_have_actionable_hints");
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "init");
    assert!(init.status.success(), "init failed: {}", init.stderr);
    let first = parse_created_id(&run_br(&workspace, ["create", "First"], "create_first").stdout);
    let second =
        parse_created_id(&run_br(&workspace, ["create", "Second"], "create_second").stdout);

    // 1. A label in front of the issue ID is named as such, not "Issue not found".
    let label_first = run_br(
        &workspace,
        ["label", "add", "backend", &first],
        "label_add_label_first",
    );
    assert_eq!(
        label_first.status.code(),
        Some(4),
        "stderr: {}",
        label_first.stderr
    );
    assert!(
        label_first.stderr.contains("Hint:") && label_first.stderr.contains("-l backend"),
        "text hint should show the -l form: {}",
        label_first.stderr
    );
    let label_first_json = run_br(
        &workspace,
        ["label", "add", "backend", &first, "--json"],
        "label_add_label_first_json",
    );
    assert_eq!(label_first_json.status.code(), Some(4));
    let error = error_payload(&label_first_json.stdout, "label_add_label_first_json");
    assert_eq!(error["code"], "VALIDATION_FAILED");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("'backend' is not an issue ID"),
        "message: {}",
        error["message"]
    );
    let hint = error["hint"].as_str().expect("label hint");
    assert!(
        hint.contains("br label add <issue...> backend") && hint.contains("-l backend"),
        "hint: {hint}"
    );
    assert_hint_flags_exist(&workspace, &["label", "add"], hint, "label_add_help");
    let remove_first = run_br(
        &workspace,
        ["label", "remove", "backend", &first, "--json"],
        "label_remove_label_first_json",
    );
    let remove_hint = error_payload(&remove_first.stdout, "label_remove_label_first_json");
    assert!(
        remove_hint["hint"]
            .as_str()
            .unwrap()
            .contains("br label remove <issue...> backend"),
        "remove hint: {}",
        remove_hint["hint"]
    );
    // The documented forms work: several positional labels and repeated -l.
    let multi = run_br(
        &workspace,
        ["label", "add", &first, "backend", "urgent"],
        "label_add_multi",
    );
    assert!(multi.status.success(), "stderr: {}", multi.stderr);
    let repeated = run_br(
        &workspace,
        [
            "label", "add", &second, "-l", "alpha", "-l", "beta", "--json",
        ],
        "label_add_repeated_flag",
    );
    assert!(repeated.status.success(), "stderr: {}", repeated.stderr);
    let show = run_br(&workspace, ["show", &first, "--json"], "show_first_labels");
    let payload: Value = serde_json::from_str(&extract_json_payload(&show.stdout)).unwrap();
    let labels = payload
        .as_array()
        .and_then(|entries| entries.first())
        .unwrap_or(&payload)["labels"]
        .clone();
    assert!(
        labels.as_array().unwrap().iter().any(|l| l == "backend")
            && labels.as_array().unwrap().iter().any(|l| l == "urgent"),
        "labels: {labels}"
    );

    // 2. Priority filters: out of range, backwards range, word instead of number.
    let out_of_range = run_br(
        &workspace,
        ["list", "--priority", "9", "--json"],
        "list_priority_9_json",
    );
    assert_eq!(out_of_range.status.code(), Some(4));
    let error = error_payload(&out_of_range.stdout, "list_priority_9_json");
    assert_eq!(error["code"], "INVALID_PRIORITY");
    let hint = error["hint"].as_str().expect("priority hint");
    assert!(
        hint.contains("0-4") && hint.contains("0-1") && hint.contains("0,2"),
        "hint should list the range and list forms: {hint}"
    );
    assert_hint_flags_exist(&workspace, &["list"], hint, "list_help");
    let backwards = run_br(
        &workspace,
        ["list", "--priority", "3-1"],
        "list_priority_backwards",
    );
    assert_eq!(backwards.status.code(), Some(4));
    assert!(
        backwards.stderr.contains("Hint:") && backwards.stderr.contains("use 1-3"),
        "backwards range hint: {}",
        backwards.stderr
    );
    let word = run_br(
        &workspace,
        ["create", "Prio", "--priority", "high", "--json"],
        "create_priority_word_json",
    );
    assert_eq!(word.status.code(), Some(4));
    let error = error_payload(&word.stdout, "create_priority_word_json");
    let hint = error["hint"].as_str().expect("priority word hint");
    assert!(hint.contains("--priority 1"), "hint: {hint}");
    assert_hint_flags_exist(&workspace, &["create"], hint, "create_help");
    let range_ok = run_br(
        &workspace,
        ["list", "--priority", "0-2", "--json"],
        "list_priority_range_ok",
    );
    assert!(range_ok.status.success(), "stderr: {}", range_ok.stderr);

    // 3. An unknown config key is written but warned about, with nearest keys.
    let unknown_key = run_br(
        &workspace,
        ["config", "set", "id.prefix", "zz"],
        "config_set_unknown_key",
    );
    assert!(
        unknown_key.status.success(),
        "stderr: {}",
        unknown_key.stderr
    );
    assert!(
        unknown_key
            .stderr
            .contains("unknown config key 'id.prefix'"),
        "stderr: {}",
        unknown_key.stderr
    );
    let unknown_key_json = run_br(
        &workspace,
        ["config", "set", "id.prefix", "zz", "--json"],
        "config_set_unknown_key_json",
    );
    assert!(unknown_key_json.status.success());
    let payload: Value =
        serde_json::from_str(&extract_json_payload(&unknown_key_json.stdout)).unwrap();
    assert!(
        payload["warning"]
            .as_str()
            .unwrap_or("")
            .contains("unknown config key"),
        "json warning: {payload}"
    );

    // 4. A mistyped dependency type names the intended one; a bogus one lists all.
    let typo = run_br(
        &workspace,
        [
            "dep",
            "add",
            &first,
            &second,
            "--type",
            "parent_child",
            "--json",
        ],
        "dep_add_type_typo_json",
    );
    assert_eq!(typo.status.code(), Some(4));
    let error = error_payload(&typo.stdout, "dep_add_type_typo_json");
    assert_eq!(error["code"], "VALIDATION_FAILED");
    let hint = error["hint"].as_str().expect("dep type hint");
    assert!(hint.contains("--type parent-child"), "hint: {hint}");
    assert_hint_flags_exist(&workspace, &["dep", "add"], hint, "dep_add_help");
    let bogus = run_br(
        &workspace,
        ["dep", "add", &first, &second, "--type", "bogus"],
        "dep_add_type_bogus",
    );
    assert_eq!(bogus.status.code(), Some(4));
    assert!(
        bogus.stderr.contains("Hint:")
            && bogus.stderr.contains("blocks")
            && bogus.stderr.contains("caused-by"),
        "bogus type hint should list the types: {}",
        bogus.stderr
    );
    let dep_ok = run_br(
        &workspace,
        ["dep", "add", &first, &second, "--type", "parent-child"],
        "dep_add_type_ok",
    );
    assert!(dep_ok.status.success(), "stderr: {}", dep_ok.stderr);

    // 5. The overwrite guard names the field and the --force escape hatch.
    // The guard is proportional (#481): only a write that keeps less than
    // half of the existing text is refused, so the seed must be long enough
    // that "rewritten" is a real loss.
    let seed = run_br(
        &workspace,
        [
            "update",
            &first,
            "--description",
            "first draft of the design: goals, constraints, and the open questions we still owe answers to",
        ],
        "update_seed_description",
    );
    assert!(seed.status.success(), "stderr: {}", seed.stderr);
    let clobber = run_br(
        &workspace,
        ["update", &first, "--description", "rewritten", "--json"],
        "update_clobber_json",
    );
    assert_eq!(clobber.status.code(), Some(4));
    let error = error_payload(&clobber.stdout, "update_clobber_json");
    assert_eq!(error["code"], "VALIDATION_FAILED");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("'description'") && message.contains("without --force"),
        "message: {message}"
    );
    let hint = error["hint"].as_str().expect("overwrite hint");
    assert!(
        hint.contains("--force") && hint.contains("br show"),
        "hint: {hint}"
    );
    assert_hint_flags_exist(&workspace, &["update"], hint, "update_help");
    let clobber_text = run_br(
        &workspace,
        ["update", &first, "--description", "rewritten"],
        "update_clobber_text",
    );
    assert!(
        clobber_text.stderr.contains("Hint:") && clobber_text.stderr.contains("--force"),
        "text hint: {}",
        clobber_text.stderr
    );
    let forced = run_br(
        &workspace,
        ["update", &first, "--description", "rewritten", "--force"],
        "update_forced",
    );
    assert!(forced.status.success(), "stderr: {}", forced.stderr);

    // 6. A bare `br sync` lists the modes it needs, and each exists.
    let bare_sync = run_br(&workspace, ["sync", "--json"], "sync_bare_json");
    assert_eq!(bare_sync.status.code(), Some(4));
    let error = error_payload(&bare_sync.stdout, "sync_bare_json");
    let message = error["message"].as_str().unwrap();
    assert!(message.contains("--flush-only"), "message: {message}");
    assert_hint_flags_exist(&workspace, &["sync"], message, "sync_help");
}

/// GH #515: a misspelled `policy.yaml` key is ignored (beads_rust#302 keeps
/// the load non-fatal), which silently disables the rule it was meant to
/// configure. The notice used to be a `tracing::warn!` that release builds
/// filter out at default verbosity (`run_br` pins `RUST_LOG=error` to match),
/// so it must be printed on stderr directly, while `--json` stdout stays
/// parseable and the command still succeeds.
#[test]
fn e2e_unknown_policy_key_warns_on_stderr_at_default_verbosity() {
    let _log = common::test_log("e2e_unknown_policy_key_warns_on_stderr_at_default_verbosity");
    let workspace = BrWorkspace::new();
    let init = run_br(&workspace, ["init"], "unknown_policy_key_init");
    assert!(init.status.success(), "init failed: {}", init.stderr);
    let issue = run_br(
        &workspace,
        ["create", "Typo probe"],
        "unknown_policy_key_create",
    );
    assert!(issue.status.success(), "create failed: {}", issue.stderr);
    let id = parse_created_id(&issue.stdout);

    fs::write(
        workspace.root.join(".beads").join("policy.yaml"),
        "close_policy:\n  require_close_reasn: {enabled: true, min_length: 40}\nworkflow:\n  strickt: true\n",
    )
    .expect("write policy with misspelled keys");

    let close = run_br(
        &workspace,
        ["close", &id, "--reason", "ok", "--json"],
        "unknown_policy_key_close",
    );
    assert!(
        close.status.success(),
        "unknown keys must stay non-fatal (beads_rust#302): {}",
        close.stderr
    );
    let payload = extract_json_payload(&close.stdout);
    serde_json::from_str::<Value>(&payload).expect("stdout stays parseable JSON");
    for key in ["close_policy.require_close_reasn", "workflow.strickt"] {
        assert!(
            close.stderr.contains(key),
            "stderr must name the unknown key {key}, got: {}",
            close.stderr
        );
    }
    assert!(
        !close.stdout.contains("require_close_reasn"),
        "the warning must not leak into JSON stdout: {}",
        close.stdout
    );
    assert_eq!(
        close.stderr.matches("require_close_reasn").count(),
        1,
        "the warning is printed once per invocation, got: {}",
        close.stderr
    );
}

const INDEPENDENT_GATE_POLICY: &str = r#"
allow_bypass: false
workflow:
  strict: true
  statuses: [open, in_progress, rework, closed]
  transitions:
    open: [in_progress]
    in_progress: [rework, closed]
    rework: [in_progress]
  gates:
    "in_progress -> closed":
      require_all: [independent_validation]
  gate_policies:
    independent_validation:
      allowed_reporters: [worker-a, verifier-b, verifier-c, lead]
      forbid_self_approval: true
      provider_reporters:
        verification-service: [verifier-b]
      override_reporters: [verifier-b, lead]
"#;

fn independent_gate_json(workspace: &BrWorkspace, args: &[&str]) -> Value {
    let mut args = args.to_vec();
    args.push("--json");
    let run = run_br(workspace, args, "independent_gate_success");
    assert!(run.status.success(), "{run:?}");
    serde_json::from_str(&run.stdout).expect("one complete JSON document on stdout")
}

fn independent_gate_workspace(policy: &str) -> (BrWorkspace, String) {
    let workspace = BrWorkspace::new();
    independent_gate_json(&workspace, &["init", "--prefix", "verify"]);
    let created = independent_gate_json(
        &workspace,
        &[
            "create",
            "Independently verified work",
            "--assignee",
            "worker-a",
            "--actor",
            "worker-a",
        ],
    );
    let id = created["id"].as_str().unwrap().to_owned();
    independent_gate_json(&workspace, &["update", &id, "--status", "in_progress"]);
    fs::write(workspace.root.join(".beads/policy.yaml"), policy).unwrap();
    (workspace, id)
}

fn independent_gate_refusal_with_code(workspace: &BrWorkspace, args: &[&str], expected_code: &str) {
    let before = prerequisite_database_state(workspace);
    let history_path = workspace.root.join(".beads/issues.history.jsonl");
    let history_before = fs::read(&history_path).ok();
    let mut args = args.to_vec();
    args.push("--json");
    let run = run_br(workspace, args, "independent_gate_refused");
    assert_eq!(run.status.code(), Some(4), "{run:?}");
    let error: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(error["error"]["code"], expected_code, "{run:?}");
    assert_eq!(prerequisite_database_state(workspace), before);
    assert_eq!(fs::read(history_path).ok(), history_before);
}

fn independent_gate_refusal(workspace: &BrWorkspace, args: &[&str]) {
    independent_gate_refusal_with_code(workspace, args, "POLICY_VIOLATION");
}

fn independent_gate_report<'a>(id: &'a str, actor: &'a str, verdict: &'a str) -> Vec<&'a str> {
    vec![
        "gate",
        "report",
        id,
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
    ]
}

#[test]
fn e2e_independent_gate_refuses_self_approval_provider_impersonation_and_unauthorized_reporters() {
    let (workspace, id) = independent_gate_workspace(INDEPENDENT_GATE_POLICY);
    for actor in ["worker-a", "stranger"] {
        independent_gate_refusal(&workspace, &independent_gate_report(&id, actor, "pass"));
    }
    let mut impersonation = independent_gate_report(&id, "verifier-c", "pass");
    impersonation[6] = "verifier-b";
    independent_gate_refusal(&workspace, &impersonation);
    independent_gate_refusal(&workspace, &["close", &id]);

    let mut mapped = independent_gate_report(&id, "verifier-b", "pass");
    mapped[6] = "verification-service";
    let report = independent_gate_json(&workspace, &mapped);
    assert_eq!(report["identity_kind"], "declared");
    assert_eq!(report["recorded_by"], "verifier-b");
    assert_eq!(report["assignee_at_report"], "worker-a");
    let list = independent_gate_json(&workspace, &["gate", "list", &id]);
    assert_eq!(list["identity_kind"], "declared");
    assert_eq!(list["history"].as_array().unwrap().len(), 1);
    assert_eq!(list["gated_transitions"][0]["satisfied"], true);
    independent_gate_json(&workspace, &["close", &id]);
}

#[test]
fn e2e_independent_gate_fail_stays_effective_until_real_rework() {
    let (workspace, id) = independent_gate_workspace(INDEPENDENT_GATE_POLICY);
    let failed = independent_gate_json(
        &workspace,
        &independent_gate_report(&id, "verifier-b", "fail"),
    );
    for actor in ["verifier-b", "verifier-c"] {
        independent_gate_refusal(&workspace, &independent_gate_report(&id, actor, "pass"));
    }
    independent_gate_json(
        &workspace,
        &["update", &id, "--title", "Edited, not reworked"],
    );
    independent_gate_refusal(
        &workspace,
        &independent_gate_report(&id, "verifier-b", "pass"),
    );
    independent_gate_refusal(&workspace, &["close", &id, "--force"]);
    independent_gate_json(&workspace, &["update", &id, "--status", "rework"]);
    independent_gate_json(&workspace, &["update", &id, "--status", "in_progress"]);
    let passed = independent_gate_json(
        &workspace,
        &independent_gate_report(&id, "verifier-c", "pass"),
    );
    assert!(
        passed["status_revision"].as_i64().unwrap() > failed["status_revision"].as_i64().unwrap()
    );
    let list = independent_gate_json(&workspace, &["gate", "list", &id]);
    let history = list["history"].as_array().unwrap();
    assert_eq!(history.len(), 2);
    assert!(
        history
            .iter()
            .any(|record| record["id"] == failed["id"] && record["passed"] == false)
    );
    assert_eq!(list["gated_transitions"][0]["satisfied"], true);
    independent_gate_json(&workspace, &["close", &id]);
}

fn assert_invalid_gate_override_arguments(workspace: &BrWorkspace, id: &str, failed_id: &str) {
    for extra in [
        vec!["--override-failure", failed_id],
        vec!["--override-reason", "Reviewed exception"],
        vec!["--override-failure", failed_id, "--override-reason", "  "],
    ] {
        let before = prerequisite_database_state(workspace);
        let mut args = independent_gate_report(id, "lead", "pass");
        args.extend(extra);
        args.push("--json");
        let refused = run_br(workspace, args, "independent_gate_invalid_override");
        assert!(!refused.status.success(), "{refused:?}");
        assert_eq!(prerequisite_database_state(workspace), before);
    }
}

#[test]
fn e2e_independent_gate_override_requires_authority_reason_and_fresh_history_head() {
    let (workspace, id) = independent_gate_workspace(INDEPENDENT_GATE_POLICY);
    let failed = independent_gate_json(
        &workspace,
        &independent_gate_report(&id, "verifier-b", "fail"),
    );
    let failed_id = failed["id"].as_i64().unwrap().to_string();
    let mut unauthorized = independent_gate_report(&id, "verifier-c", "pass");
    unauthorized.extend([
        "--override-failure",
        &failed_id,
        "--override-reason",
        "Reviewed",
    ]);
    independent_gate_refusal(&workspace, &unauthorized);
    assert_invalid_gate_override_arguments(&workspace, &id, &failed_id);
    let newer = independent_gate_json(
        &workspace,
        &independent_gate_report(&id, "verifier-c", "fail"),
    );
    let mut override_args = independent_gate_report(&id, "lead", "pass");
    override_args.extend([
        "--override-failure",
        &failed_id,
        "--override-reason",
        "Reviewed exception",
    ]);
    independent_gate_refusal(&workspace, &override_args);
    let newer_id = newer["id"].as_i64().unwrap().to_string();
    override_args[14] = &newer_id;
    override_args.extend(["--note", "Retain both failed observations"]);
    let accepted = independent_gate_json(&workspace, &override_args);
    assert_eq!(accepted["recorded_by"], "lead");
    assert_eq!(accepted["override_reason"], "Reviewed exception");
    let list = independent_gate_json(&workspace, &["gate", "list", &id]);
    let history = list["history"].as_array().unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(
        history
            .iter()
            .filter(|record| record["passed"] == false)
            .count(),
        2
    );
    assert_eq!(list["gated_transitions"][0]["satisfied"], true);
    independent_gate_json(
        &workspace,
        &independent_gate_report(&id, "verifier-b", "fail"),
    );
    independent_gate_refusal(&workspace, &["close", &id]);
}

#[test]
fn e2e_independent_gate_audit_survives_portable_history_roundtrip() {
    let (workspace, id) = independent_gate_workspace(INDEPENDENT_GATE_POLICY);
    let failed = independent_gate_json(
        &workspace,
        &independent_gate_report(&id, "verifier-b", "fail"),
    );
    let failed_id = failed["id"].as_i64().unwrap().to_string();
    let mut args = independent_gate_report(&id, "lead", "pass");
    args.extend([
        "--override-failure",
        &failed_id,
        "--override-reason",
        "Documented exception",
        "--note",
        "External review record",
    ]);
    independent_gate_json(&workspace, &args);
    independent_gate_json(&workspace, &["sync", "--flush-only"]);
    let original = independent_gate_json(&workspace, &["gate", "list", &id]);

    let restored = BrWorkspace::new();
    independent_gate_json(&restored, &["init", "--prefix", "verify"]);
    for name in ["issues.jsonl", "issues.history.jsonl", "policy.yaml"] {
        fs::copy(
            workspace.root.join(".beads").join(name),
            restored.root.join(".beads").join(name),
        )
        .unwrap();
    }
    independent_gate_json(&restored, &["sync", "--import-only"]);
    let imported = independent_gate_json(&restored, &["gate", "list", &id]);
    let before = original["history"].as_array().unwrap();
    let after = imported["history"].as_array().unwrap();
    assert_eq!(before.len(), 2);
    assert_eq!(after.len(), before.len());
    for (source, destination) in before.iter().zip(after) {
        for field in [
            "issue_id",
            "from_status",
            "to_status",
            "gate",
            "provider",
            "passed",
            "note",
            "recorded_by",
            "recorded_at",
            "assignee_at_report",
            "override_reason",
        ] {
            assert_eq!(
                destination[field], source[field],
                "changed audit field {field}"
            );
        }
    }
    assert_eq!(imported["gated_transitions"][0]["satisfied"], true);
    independent_gate_json(&restored, &["close", &id]);
}

#[test]
#[allow(clippy::too_many_lines)]
fn e2e_independent_gate_known_peer_fail_blocks_local_pass_until_rework() {
    for receive_mode in ["--import-only", "--flush-only", "auto-close"] {
        let (local, id) = independent_gate_workspace(INDEPENDENT_GATE_POLICY);
        independent_gate_json(&local, &["sync", "--flush-only"]);

        // Both clones start from the same issue and audit history. Gate reports
        // leave the issue anchor unchanged, so these are concurrent branches of
        // one verification attempt, without editing any database or audit rows.
        let peer = BrWorkspace::new();
        independent_gate_json(&peer, &["init", "--prefix", "verify"]);
        for name in ["issues.jsonl", "issues.history.jsonl", "policy.yaml"] {
            fs::copy(
                local.root.join(".beads").join(name),
                peer.root.join(".beads").join(name),
            )
            .unwrap();
        }
        independent_gate_json(&peer, &["sync", "--import-only"]);
        let local_pass =
            independent_gate_json(&local, &independent_gate_report(&id, "verifier-c", "pass"));
        let peer_fail =
            independent_gate_json(&peer, &independent_gate_report(&id, "verifier-b", "fail"));
        independent_gate_json(&peer, &["sync", "--flush-only"]);
        for name in ["issues.jsonl", "issues.history.jsonl"] {
            if receive_mode == "auto-close" && name == "issues.jsonl" {
                continue;
            }
            fs::copy(
                peer.root.join(".beads").join(name),
                local.root.join(".beads").join(name),
            )
            .unwrap();
        }
        if receive_mode == "auto-close" {
            let refused = run_br(
                &local,
                ["close", &id, "--json"],
                "observe_peer_gate_conflict",
            );
            assert_eq!(refused.status.code(), Some(4), "{refused:?}");
            let error: Value = serde_json::from_str(&refused.stdout).unwrap();
            assert_eq!(error["error"]["code"], "POLICY_VIOLATION");
            assert_eq!(
                independent_gate_json(&local, &["show", &id])[0]["status"],
                "in_progress"
            );
        } else if receive_mode == "--flush-only" {
            independent_gate_json(&local, &["sync", receive_mode, "--force"]);
        } else {
            independent_gate_json(&local, &["sync", receive_mode]);
        }

        let list = independent_gate_json(&local, &["gate", "list", &id]);
        assert_eq!(list["history"].as_array().unwrap().len(), 1);
        assert_eq!(list["history"][0]["id"], local_pass["id"]);
        assert_eq!(list["history"][0]["passed"], true);
        let conflicts = list["history_conflicts"].as_array().unwrap();
        assert_eq!(conflicts.len(), 1, "{list}");
        assert_eq!(conflicts[0]["active"], true);
        assert_eq!(list["gated_transitions"][0]["satisfied"], false);
        assert_eq!(
            list["gated_transitions"][0]["gates"][0]["history_conflict_ids"][0],
            conflicts[0]["id"]
        );
        let evidence = conflicts[0]["evidence"].clone();
        let gate_table = &evidence["gate_history"];
        let incoming_row = &gate_table["rows"][0];
        for field in [
            "issue_id",
            "from_status",
            "to_status",
            "gate",
            "provider",
            "passed",
            "recorded_by",
            "recorded_at",
            "assignee_at_report",
            "override_reason",
        ] {
            let column = gate_table["columns"]
                .as_array()
                .unwrap()
                .iter()
                .position(|name| name.as_str() == Some(field))
                .unwrap();
            let expected = if field == "passed" {
                Value::from(i64::from(peer_fail[field].as_bool().unwrap()))
            } else {
                peer_fail[field].clone()
            };
            assert_eq!(incoming_row[column], expected, "lost field {field}");
        }
        assert!(
            !evidence["status_events"]["rows"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        // Replay is idempotent. The refusal is durable in storage even when the
        // caller explicitly disables automatic import for a later operation.
        independent_gate_json(&local, &["sync", "--import-only"]);
        let repeated = independent_gate_json(&local, &["gate", "list", &id]);
        assert_eq!(repeated["history_conflicts"], list["history_conflicts"]);
        independent_gate_refusal(&local, &["close", &id, "--no-auto-import"]);
        let mut pass = independent_gate_report(&id, "verifier-b", "pass");
        pass.push("--no-auto-import");
        independent_gate_refusal(&local, &pass);

        // A new FAIL is still reportable, but even an otherwise authorized
        // override cannot settle the ordering of two independent histories.
        let failed =
            independent_gate_json(&local, &independent_gate_report(&id, "verifier-c", "fail"));
        let failed_id = failed["id"].as_i64().unwrap().to_string();
        let mut override_args = independent_gate_report(&id, "lead", "pass");
        override_args.extend([
            "--override-failure",
            &failed_id,
            "--override-reason",
            "Reviewed local failure only",
            "--no-auto-import",
        ]);
        independent_gate_refusal(&local, &override_args);

        // A subsequent publication and third clone retain both the incoming
        // verdict's complete attribution and the unresolved conflict barrier.
        independent_gate_json(&local, &["sync", "--flush-only"]);
        let restored = BrWorkspace::new();
        independent_gate_json(&restored, &["init", "--prefix", "verify"]);
        for name in ["issues.jsonl", "issues.history.jsonl", "policy.yaml"] {
            fs::copy(
                local.root.join(".beads").join(name),
                restored.root.join(".beads").join(name),
            )
            .unwrap();
        }
        independent_gate_json(&restored, &["sync", "--import-only"]);
        let imported = independent_gate_json(&restored, &["gate", "list", &id]);
        assert_eq!(imported["history_conflicts"][0]["evidence"], evidence);
        assert_eq!(imported["history_conflicts"][0]["active"], true);
        assert_eq!(imported["gated_transitions"][0]["satisfied"], false);
        independent_gate_refusal(&restored, &["close", &id, "--no-auto-import"]);

        independent_gate_json(&local, &["update", &id, "--status", "rework"]);
        independent_gate_json(&local, &["update", &id, "--status", "in_progress"]);
        independent_gate_json(&local, &independent_gate_report(&id, "verifier-b", "pass"));
        let reworked = independent_gate_json(&local, &["gate", "list", &id]);
        assert_eq!(reworked["history_conflicts"][0]["active"], false);
        assert_eq!(reworked["history_conflicts"][0]["evidence"], evidence);
        assert_eq!(reworked["history"].as_array().unwrap().len(), 3);
        assert_eq!(reworked["gated_transitions"][0]["satisfied"], true);
        independent_gate_json(&local, &["close", &id]);
    }
}

#[test]
fn e2e_independent_gate_policy_tightening_rejects_old_self_approval_and_reassignment() {
    let unrestricted = INDEPENDENT_GATE_POLICY
        .split("  gate_policies:")
        .next()
        .unwrap();
    let (workspace, id) = independent_gate_workspace(unrestricted);
    independent_gate_json(
        &workspace,
        &independent_gate_report(&id, "worker-a", "pass"),
    );
    fs::write(
        workspace.root.join(".beads/policy.yaml"),
        INDEPENDENT_GATE_POLICY,
    )
    .unwrap();
    independent_gate_refusal(&workspace, &["close", &id]);
    // #301 routes terminal `--status closed` through `br close` before close-policy gates.
    independent_gate_refusal_with_code(
        &workspace,
        &[
            "update",
            &id,
            "--assignee",
            "verifier-c",
            "--status",
            "closed",
        ],
        "VALIDATION_FAILED",
    );
    independent_gate_json(&workspace, &["update", &id, "--assignee", "verifier-c"]);
    independent_gate_refusal(&workspace, &["close", &id]);
    let list = independent_gate_json(&workspace, &["gate", "list", &id]);
    assert_eq!(list["history"].as_array().unwrap().len(), 1);
    assert_eq!(list["gated_transitions"][0]["satisfied"], false);
}

#[test]
fn e2e_independent_gate_reevaluates_current_reporter_and_provider_authorization() {
    let (workspace, id) = independent_gate_workspace(INDEPENDENT_GATE_POLICY);
    let mut args = independent_gate_report(&id, "verifier-b", "pass");
    args[6] = "verification-service";
    independent_gate_json(&workspace, &args);
    let policy_path = workspace.root.join(".beads/policy.yaml");
    for policy in [
        INDEPENDENT_GATE_POLICY.replace(
            "verification-service: [verifier-b]",
            "verification-service: [verifier-c]",
        ),
        INDEPENDENT_GATE_POLICY.replace(
            "allowed_reporters: [worker-a, verifier-b, verifier-c, lead]",
            "allowed_reporters: []",
        ),
    ] {
        fs::write(&policy_path, policy).unwrap();
        independent_gate_refusal(&workspace, &["close", &id]);
        let list = independent_gate_json(&workspace, &["gate", "list", &id]);
        assert_eq!(list["history"].as_array().unwrap().len(), 1);
        assert_eq!(list["gated_transitions"][0]["satisfied"], false);
    }
    independent_gate_refusal(&workspace, &args);
    fs::write(&policy_path, INDEPENDENT_GATE_POLICY).unwrap();
    // #301 routes terminal `--status closed` through `br close` before close-policy gates.
    independent_gate_refusal_with_code(
        &workspace,
        &[
            "update",
            &id,
            "--assignee",
            "verifier-b",
            "--status",
            "closed",
        ],
        "VALIDATION_FAILED",
    );
    // Also verify single-command prospective-assignee enforcement on a non-terminal gated transition.
    let gated_rework_policy = INDEPENDENT_GATE_POLICY.replace(
        "    \"in_progress -> closed\":\n      require_all: [independent_validation]\n",
        "    \"in_progress -> closed\":\n      require_all: [independent_validation]\n    \"in_progress -> rework\":\n      require_all: [independent_validation]\n",
    );
    fs::write(&policy_path, &gated_rework_policy).unwrap();
    let mut rework_pass = independent_gate_report(&id, "verifier-b", "pass");
    rework_pass[6] = "verification-service";
    rework_pass[12] = "rework";
    independent_gate_json(&workspace, &rework_pass);
    independent_gate_refusal(
        &workspace,
        &[
            "update",
            &id,
            "--assignee",
            "verifier-b",
            "--status",
            "rework",
        ],
    );
    fs::write(policy_path, INDEPENDENT_GATE_POLICY).unwrap();
    independent_gate_json(&workspace, &["close", &id]);
}

#[test]
fn e2e_independent_gate_reviewer_threshold_counts_declared_actors_on_the_right_gate() {
    let policy = r#"
workflow:
  strict: true
  gates:
    "in_progress -> closed":
      require_all: [{min_reviewers: 2}, ci_green]
  gate_policies:
    min_reviewers:
      allowed_reporters: [alice, bob]
      forbid_self_approval: true
      provider_reporters:
        reviewer:alice: [alice]
        reviewer:alice-alias: [alice]
        reviewer:bob: [bob]
"#;
    let (workspace, id) = independent_gate_workspace(policy);
    for provider in ["reviewer:alice", "reviewer:alice-alias"] {
        let mut args = independent_gate_report(&id, "alice", "pass");
        args[4] = "min_reviewers";
        args[6] = provider;
        independent_gate_json(&workspace, &args);
    }
    let mut unrelated = independent_gate_report(&id, "bob", "pass");
    unrelated[4] = "ci_green";
    unrelated[6] = "reviewer:bob";
    independent_gate_json(&workspace, &unrelated);
    independent_gate_refusal(&workspace, &["close", &id]);
    let mut reviewer = unrelated;
    reviewer[4] = "min_reviewers";
    independent_gate_json(&workspace, &reviewer);
    independent_gate_json(&workspace, &["close", &id]);
}

#[test]
fn e2e_independent_gate_shared_provider_retains_each_reviewers_approval() {
    let policy = r#"
allow_bypass: false
workflow:
  strict: true
  gates:
    "in_progress -> closed":
      require_all: [min_reviewers, {min_reviewers: 2}]
  gate_policies:
    min_reviewers:
      allowed_reporters: [alice, bob, lead]
      forbid_self_approval: true
      provider_reporters:
        review-service: [alice, bob, lead]
        reviewer:alice-alias: [alice]
      override_reporters: [lead]
"#;
    let (workspace, id) = independent_gate_workspace(policy);
    let report = |actor, verdict| {
        let mut args = independent_gate_report(&id, actor, verdict);
        args[4] = "min_reviewers";
        args[6] = "review-service";
        independent_gate_json(&workspace, &args)
    };
    report("alice", "pass");
    let mut alias = independent_gate_report(&id, "alice", "pass");
    alias[4] = "min_reviewers";
    alias[6] = "reviewer:alice-alias";
    independent_gate_json(&workspace, &alias);
    independent_gate_refusal(&workspace, &["close", &id]);
    report("bob", "pass");
    let approved = independent_gate_json(&workspace, &["gate", "list", &id]);
    assert_eq!(approved["gated_transitions"][0]["satisfied"], true);
    assert_eq!(approved["history"].as_array().unwrap().len(), 3);

    let failure = report("bob", "fail");
    independent_gate_refusal(&workspace, &["close", &id]);
    let latest = failure["id"].as_i64().unwrap().to_string();
    let mut override_args = independent_gate_report(&id, "lead", "pass");
    override_args[4] = "min_reviewers";
    override_args[6] = "review-service";
    override_args.extend([
        "--override-failure",
        &latest,
        "--override-reason",
        "Reviewed failure; prior votes must remain invalidated",
    ]);
    independent_gate_json(&workspace, &override_args);
    independent_gate_refusal(&workspace, &["close", &id]);
    report("bob", "pass");
    let after = independent_gate_json(&workspace, &["gate", "list", &id]);
    let history = after["history"].as_array().unwrap();
    assert_eq!(history.len(), 6);
    assert_eq!(
        history
            .iter()
            .filter(|record| record["passed"] == false)
            .count(),
        1
    );
    assert_eq!(after["gated_transitions"][0]["satisfied"], true);
    independent_gate_json(&workspace, &["close", &id]);
}

#[test]
fn e2e_independent_gate_rejects_shadowed_and_unreachable_rules_before_mutation() {
    let (workspace, id) = independent_gate_workspace(INDEPENDENT_GATE_POLICY);
    let policy_path = workspace.root.join(".beads/policy.yaml");
    let history_path = workspace.root.join(".beads/issues.history.jsonl");
    let mut invalid_policies = [
        "in_progress closed",
        "in_progress -> closed -> archived",
        " -> closed",
        "in_progress -> ",
        "in_progress -> clsoed",
    ]
    .into_iter()
    .map(|key| INDEPENDENT_GATE_POLICY.replace("in_progress -> closed", key))
    .collect::<Vec<_>>();
    invalid_policies.push(INDEPENDENT_GATE_POLICY.replace(
        "  gates:\n",
        "  gates:\n    '  IN_PROGRESS  ->  CLOSED  ': {}\n",
    ));
    for policy in invalid_policies {
        fs::write(&policy_path, &policy).unwrap();
        let before = prerequisite_database_state(&workspace);
        let history_before = fs::read(&history_path).ok();
        for args in [
            vec!["close", &id, "--json"],
            vec!["update", &id, "--status", "closed", "--json"],
        ] {
            let refused = run_br(&workspace, args, "invalid_independent_gate_rule");
            assert_eq!(refused.status.code(), Some(7), "{policy}\n{refused:?}");
            let error: Value = serde_json::from_str(&refused.stdout).unwrap();
            assert_eq!(error["error"]["code"], "CONFIG_ERROR", "{refused:?}");
            assert_eq!(prerequisite_database_state(&workspace), before);
            assert_eq!(fs::read(&history_path).ok(), history_before);
        }
    }
    fs::write(policy_path, INDEPENDENT_GATE_POLICY).unwrap();
    independent_gate_refusal(&workspace, &["close", &id]);
}

#[test]
fn e2e_independent_gate_unrestricted_policy_preserves_legacy_overwrite_behavior() {
    let unrestricted = INDEPENDENT_GATE_POLICY
        .split("  gate_policies:")
        .next()
        .unwrap();
    let (workspace, id) = independent_gate_workspace(unrestricted);
    independent_gate_json(
        &workspace,
        &independent_gate_report(&id, "verifier-b", "fail"),
    );
    let mut pass = independent_gate_report(&id, "worker-a", "pass");
    pass[6] = "verifier-b";
    independent_gate_json(&workspace, &pass);
    let list = independent_gate_json(&workspace, &["gate", "list", &id]);
    assert_eq!(list["history"].as_array().unwrap().len(), 2);
    assert_eq!(list["gated_transitions"][0]["satisfied"], true);
    independent_gate_json(&workspace, &["close", &id]);
}
