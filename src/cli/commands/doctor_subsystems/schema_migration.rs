//! Explicit, receipt-bound schema migration lifecycle.
//!
//! Ordinary storage opens never cross a schema-version boundary. This module
//! is the sole operator-facing path for a reviewed migration:
//!
//! 1. `plan` observes the complete logical database plus the raw SQLite file
//!    family and emits a deterministic token over the logical state. Raw
//!    sidecar bytes are reported but not token-bound because checkpoint and
//!    close can rewrite them without changing database semantics.
//! 2. `apply` recomputes that logical plan under database-family write
//!    authority, refuses semantic drift, writes a verified recovery bundle of
//!    the then-current raw family, and then runs only the reviewed migration
//!    steps in one `BEGIN IMMEDIATE` transaction. After commit it checkpoints,
//!    rebuilds indexes, rewrites database pages, closes the writer, and requires
//!    a clean all-row integrity result from a fresh connection. A current-schema
//!    database with only known page-layout diagnostics can use the same
//!    receipt-bound path for maintenance without replaying schema steps.
//! 3. `undo` verifies that the live logical state is still the exact applied
//!    state, quarantines every current family member, and restores every
//!    pre-migration byte without deleting anything.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::franken_sync::Connection;
use crate::franken_sync::compat::{OpenFlags, open_with_flags};
use crate::franken_sync::wal_index::DatabaseReplacementExclusion;
use chrono::Utc;
use fsqlite_types::SqliteValue;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cli::{
    DoctorMigrateSchemaApplyArgs, DoctorMigrateSchemaArgs, DoctorMigrateSchemaCommand,
    DoctorMigrateSchemaPlanArgs, DoctorMigrateSchemaRecoverArgs, DoctorMigrateSchemaUndoArgs,
};
use crate::config;
use crate::error::{BeadsError, Result};
use crate::output::OutputContext;
use crate::storage::schema::{
    CURRENT_SCHEMA_VERSION, REVIEWED_LEGACY_V15_RETIRED_INDEXES,
    REVIEWED_MIGRATION_SOURCE_VERSIONS, ReviewedRuntimeSchemaUpgrade,
    ReviewedSchemaMigrationEffects, apply_reviewed_legacy_v15_core_conversion_in_transaction,
    apply_reviewed_runtime_schema_upgrade_in_transaction,
    attest_reviewed_migration_source_core_tables, is_reviewed_dependency_retired_index,
    is_reviewed_migration_managed_index, refuse_schema_repair_during_pending_merge,
    reviewed_runtime_schema_upgrade, reviewed_schema19_runtime_compatible,
    reviewed_schema20_runtime_compatible, run_reviewed_schema_migration_steps_in_transaction,
    runtime_schema_compatible,
};
use crate::sync::{DatabaseFamilyWriteLock, DatabaseTargetAuthorityState};

mod hash_refresh;
mod legacy_v4;
#[cfg(test)]
mod pending_merge_tests;
use legacy_v4::LegacyV4Projection;

const PLAN_SCHEMA: &str = "br.doctor.schema_migration.plan.v1";
const PREPARED_SCHEMA: &str = "br.doctor.schema_migration.prepared.v1";
const COMMIT_READY_SCHEMA: &str = "br.doctor.schema_migration.commit_ready.v1";
const APPLIED_SCHEMA: &str = "br.doctor.schema_migration.applied.v1";
const FAILED_SCHEMA: &str = "br.doctor.schema_migration.failed.v1";
const PREINSTALL_RESTORED_SCHEMA: &str = "br.doctor.schema_migration.preinstall_restored.v1";
const UNDO_SCHEMA: &str = "br.doctor.schema_migration.undo.v1";
const FAMILY_SUFFIXES: &[&str] = &["", "-wal", "-shm", "-journal"];
const MIGRATION_RECEIPT_NAMES: &[&str] = &[
    "prepared.json",
    "commit-ready.json",
    "applied.json",
    "failed.json",
    "preinstall-restored.json",
    "undo-prepared.json",
    "undone.json",
];
const MAX_RECEIPT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RawComponentWitness {
    suffix: String,
    present: bool,
    length: Option<u64>,
    sha256: Option<String>,
    unix_mode: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct RawFamilyWitness {
    components: Vec<RawComponentWitness>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct LogicalTableWitness {
    name: String,
    row_count: u64,
    rows_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct LogicalDatabaseWitness {
    user_version: u32,
    integrity_check: String,
    schema_sha256: String,
    contents_sha256: String,
    tables: Vec<LogicalTableWitness>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct LegacyTableProjection {
    #[serde(flatten)]
    table: LogicalTableWitness,
    rowid_included: bool,
}

/// An apply-time preservation proof, deliberately separate from persisted v1
/// receipts. The old logical witness is a value multiset and cannot detect a
/// changed hidden rowid (which changes config/metadata duplicate precedence).
/// Source columns also let additive migrations prove every pre-existing value
/// without treating the newly added columns as lost source data.
#[derive(Debug)]
struct ReviewedTablePreservation {
    name: String,
    columns: Vec<String>,
    projection: LegacyTableProjection,
    candidate: Option<hash_refresh::CandidateIssueProjection>,
}

#[derive(Debug, PartialEq, Eq)]
struct ReviewedSchemaObjectPreservation {
    object_type: String,
    name: String,
    table: String,
    /// Historical v1/v2 profile encoding; never reinterpret installed receipts.
    fingerprint: String,
    /// Live comparisons also retain quotation kind. An unresolved SQLite
    /// double-quoted identifier can be a string, even when its spelling could
    /// otherwise be emitted bare. Removing those quotes can change semantics.
    quoted_fingerprint: String,
}

#[derive(Debug)]
struct ReviewedStatePreservation {
    application_id: i64,
    tables: Vec<ReviewedTablePreservation>,
    schema: Vec<ReviewedSchemaObjectPreservation>,
    added_empty_sequences: Vec<String>,
    close_metadata_column_added: bool,
    gate_reporter_columns_added: bool,
    comment_revisions_added: bool,
}

/// The expected destination, computed from the admitted source before any
/// write. Unlike the general logical witness, this also binds hidden rowids.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct LegacyV15Projection {
    profile: String,
    // Older receipts retain their original eight-column projection and DDL
    // witness. New plans bind the nullable addition in the existing token.
    #[serde(default, skip_serializing_if = "is_false")]
    closed_by_column_added: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    gate_reporter_columns_added: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    comment_revisions_added: bool,
    tables: Vec<LegacyTableProjection>,
    preserved_schema_sha256: String,
    retired_indexes: Vec<String>,
}

const LEGACY_SCHEMA19_PRESERVATION_PROFILE: &str = "schema19-layout-preservation-v1";
const PREVIOUS_SCHEMA19_PRESERVATION_PROFILE: &str = "schema19-layout-preservation-v2";
const SCHEMA19_PRESERVATION_PROFILE: &str = "schema19-layout-preservation-v3";

#[derive(Clone, Copy)]
enum PreservationTextEncoding {
    /// Persisted v1 witnesses used `SmallText`'s lossy UTF-8 string view.
    LegacyLossyUtf8,
    /// SQLite TEXT may contain bytes that are not valid UTF-8.
    ExactBytes,
}

/// Bind original storage values and hidden rowids as well as the layout.
/// Absent on historical receipts so their token serialization is unchanged.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Schema19PreservationProfile {
    profile: String,
    source_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct MigrationForecast {
    from_version: u32,
    to_version: u32,
    content_hash_rows_rebuilt: usize,
    gate_result_history_created: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    gate_reporter_columns_added: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    comment_revisions_added: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    prerequisites_column_added: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    dependency_type_key_added: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_v15_conversion: Option<LegacyV15Projection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_v4_conversion: Option<LegacyV4Projection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_hash_refresh_profile: Option<String>,
    /// The released and current layouts both declare schema 19. Bind the
    /// precise additive transition instead of treating equal versions as a
    /// maintenance-only operation or accepting arbitrary runtime repairs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) schema19_runtime_upgrade: Option<ReviewedRuntimeSchemaUpgrade>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schema19_preservation: Option<Schema19PreservationProfile>,
    /// Persistent operator metadata lives in SQLite's header rather than a
    /// table. Keep historical receipt serialization intact while binding every
    /// new plan to the committed value, including a value held only in WAL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    application_id: Option<i64>,
    #[serde(default, skip_serializing_if = "is_false")]
    post_migration_maintenance: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct MigrationPlanReceipt {
    schema_version: String,
    pub(super) eligible: bool,
    database_path: String,
    pub(super) from_version: u32,
    pub(super) to_version: u32,
    raw_witness: RawFamilyWitness,
    logical_witness: LogicalDatabaseWitness,
    pub(super) forecast: Option<MigrationForecast>,
    pub(super) plan_token: Option<String>,
    apply_command: Option<String>,
    pub(super) note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PreparedMigrationReceipt {
    schema_version: String,
    run_id: String,
    database_path: String,
    plan_token: String,
    marked_at: String,
    forecast: MigrationForecast,
    raw_before: RawFamilyWitness,
    logical_before: LogicalDatabaseWitness,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CommitReadyMigrationReceipt {
    schema_version: String,
    run_id: String,
    database_path: String,
    plan_token: String,
    prepared_receipt_sha256: String,
    marked_at: String,
    forecast: MigrationForecast,
    effects: ReviewedSchemaMigrationEffectsReceipt,
    raw_before: RawFamilyWitness,
    logical_before: LogicalDatabaseWitness,
    logical_after: LogicalDatabaseWitness,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AppliedMigrationReceipt {
    schema_version: String,
    run_id: String,
    database_path: String,
    plan_token: String,
    prepared_receipt_sha256: String,
    marked_at: String,
    forecast: MigrationForecast,
    effects: ReviewedSchemaMigrationEffectsReceipt,
    raw_before: RawFamilyWitness,
    logical_before: LogicalDatabaseWitness,
    raw_after: Option<RawFamilyWitness>,
    logical_after: Option<LogicalDatabaseWitness>,
    attested: bool,
    attestation_errors: Vec<String>,
    undo_command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FailedMigrationReceipt {
    schema_version: String,
    run_id: String,
    database_path: String,
    plan_token: String,
    marked_at: String,
    error: String,
    // Additive diagnostic marker naming the maintenance/install stage that was
    // in progress when the failure surfaced (issue #443/#446 made Windows
    // failures undiagnosable without it). Optional so pre-existing receipts
    // keep deserializing and the schema string stays `failed.v1`; nothing
    // validates receipts strictly against unknown or missing fields
    // (`validate_failed_against_commit_ready` compares only identity fields).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed_stage: Option<String>,
    raw_before: RawFamilyWitness,
    logical_before: LogicalDatabaseWitness,
    raw_observed_after_failure: Option<RawFamilyWitness>,
    logical_observed_after_failure: Option<LogicalDatabaseWitness>,
}

/// Terminal proof that a failed pre-install intent has restored its original
/// family. Keep the failure receipt immutable: its observed state can describe
/// a partial family and must not be rewritten to stand for later recovery.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct PreinstallRestoredMigrationReceipt {
    schema_version: String,
    run_id: String,
    database_path: String,
    plan_token: String,
    commit_ready_receipt_sha256: String,
    failed_receipt_sha256: String,
    raw_restored: RawFamilyWitness,
    logical_restored: LogicalDatabaseWitness,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct ReviewedSchemaMigrationEffectsReceipt {
    from_version: u32,
    to_version: u32,
    content_hash_rows_rebuilt: usize,
    gate_result_history_created: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    gate_reporter_columns_added: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    comment_revisions_added: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    prerequisites_column_added: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    dependency_type_key_added: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    legacy_v15_tables_converted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schema19_runtime_upgrade: Option<ReviewedRuntimeSchemaUpgrade>,
    #[serde(default, skip_serializing_if = "is_false")]
    post_migration_maintenance_completed: bool,
}

impl From<ReviewedSchemaMigrationEffects> for ReviewedSchemaMigrationEffectsReceipt {
    fn from(value: ReviewedSchemaMigrationEffects) -> Self {
        Self {
            from_version: value.from_version,
            to_version: value.to_version,
            content_hash_rows_rebuilt: value.content_hash_rows_rebuilt,
            gate_result_history_created: value.gate_result_history_created,
            gate_reporter_columns_added: value.gate_reporter_columns_added,
            comment_revisions_added: value.comment_revisions_added,
            prerequisites_column_added: value.prerequisites_column_added,
            dependency_type_key_added: value.dependency_type_key_added,
            legacy_v15_tables_converted: false,
            schema19_runtime_upgrade: None,
            post_migration_maintenance_completed: false,
        }
    }
}

// serde's `skip_serializing_if` contract requires `fn(&T) -> bool`.
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UndoReceipt {
    schema_version: String,
    run_id: String,
    dry_run: bool,
    database_path: String,
    quarantine_path: String,
    applied_receipt_sha256: String,
    raw_expected_before: RawFamilyWitness,
    logical_expected_before: LogicalDatabaseWitness,
    raw_live_before_undo: RawFamilyWitness,
    logical_live_before_undo: Option<LogicalDatabaseWitness>,
    raw_restored: Option<RawFamilyWitness>,
    logical_restored: Option<LogicalDatabaseWitness>,
}

#[derive(Serialize)]
struct PlanTokenMaterial<'a> {
    contract: &'static str,
    database_path: &'a str,
    from_version: u32,
    to_version: u32,
    logical_witness: &'a LogicalDatabaseWitness,
    forecast: &'a MigrationForecast,
}

pub(super) struct MigrationContext {
    pub(super) beads_dir: PathBuf,
    pub(super) db_path: PathBuf,
    pub(super) write_authority: Arc<DatabaseFamilyWriteLock>,
}

/// Refuse ordinary database admission while a reviewed replacement is unfinished.
///
/// Process death releases native and namespace locks between family-member
/// moves. The durable migration receipts still identify that unsafe interval,
/// even when the live main alone looks like a valid current-schema database.
/// This check reads receipts only; it neither opens the database nor hashes
/// archived payloads. Completed runs do not bind later ordinary tracker writes.
///
/// Callers must retain writer authority or a shared opener lease from this
/// check through storage admission. Explicit migration recovery uses its own
/// stronger family proofs instead. Native SQLite and older br releases do not
/// consult this fence.
///
/// # Errors
///
/// Returns a conflict when this routed database has an unfinished transition
/// or the retained receipt chain cannot establish completion safely.
pub fn refuse_incomplete_database_transition(beads_dir: &Path, db_path: &Path) -> Result<()> {
    let directories = migration_receipt_directories(beads_dir, db_path)?;
    if directories.runs.is_empty() {
        return Ok(());
    }
    let requested = crate::sync::canonical_database_authority_path(db_path)?;
    for run_dir in directories.runs {
        require_completed_migration_run(beads_dir, &requested, &run_dir)
            .map_err(|error| migration_startup_refusal(db_path, &run_dir, error))?;
    }
    Ok(())
}

/// Apply may resume its own unfinished installation, but must not supersede
/// an unfinished undo. Restoring the original main can make its old plan token
/// valid again before undo has restored the whole family and published its
/// completion receipt. Reuse the startup chain validator, including canonical
/// route matching, without requiring completed historical runs to describe
/// today's live generation.
fn refuse_apply_during_unfinished_undo(beads_dir: &Path, db_path: &Path) -> Result<()> {
    let directories = migration_receipt_directories(beads_dir, db_path)?;
    if directories.runs.is_empty() {
        return Ok(());
    }
    let requested = crate::sync::canonical_database_authority_path(db_path)?;
    for run_dir in directories.runs {
        if secure_file_metadata(&run_dir.join("undo-prepared.json"))?.is_some() {
            require_completed_migration_run(beads_dir, &requested, &run_dir)
                .map_err(|error| migration_startup_refusal(db_path, &run_dir, error))?;
        }
    }
    Ok(())
}

/// Observe a private database copy without creating any source lock files.
///
/// A migration must publish its durable intent before moving live family
/// members. Bind the complete receipt generation on both sides of a private
/// observation so that even an apply followed by an undo cannot make an
/// intermediate family look like a stable observation. The callback must not
/// publish its result until this function returns successfully.
///
/// # Errors
///
/// Returns an admission conflict when either receipt generation is unfinished
/// or changes during observation. Otherwise preserves the callback's result,
/// including any observation error.
pub fn with_database_transition_observation<T>(
    beads_dir: &Path,
    db_path: &Path,
    observe: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let before = completed_migration_receipt_generation(beads_dir, db_path)?;
    let observed = observe();
    let after = completed_migration_receipt_generation(beads_dir, db_path)?;
    require_unchanged_migration_receipt_generation(beads_dir, db_path, &before, &after)?;
    observed
}

#[derive(PartialEq, Eq)]
struct MigrationReceiptDirectories {
    recovery_present: bool,
    migrations_present: bool,
    runs: Vec<PathBuf>,
}

fn migration_receipt_directories(
    beads_dir: &Path,
    db_path: &Path,
) -> Result<MigrationReceiptDirectories> {
    let mut observed = MigrationReceiptDirectories {
        recovery_present: false,
        migrations_present: false,
        runs: Vec::new(),
    };
    let root = migration_runs_root(beads_dir);
    for directory in [beads_dir.join(".br_recovery"), root.clone()] {
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                if directory == root {
                    observed.migrations_present = true;
                } else {
                    observed.recovery_present = true;
                }
            }
            Ok(_) => {
                return Err(migration_startup_refusal(
                    db_path,
                    &directory,
                    "recovery receipts are not in a regular directory",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(observed),
            Err(error) => return Err(migration_startup_refusal(db_path, &directory, error)),
        }
    }
    let mut runs = fs::read_dir(&root)
        .and_then(std::iter::Iterator::collect::<std::io::Result<Vec<_>>>)
        .map_err(|error| migration_startup_refusal(db_path, &root, error))?;
    runs.sort_by_key(std::fs::DirEntry::file_name);
    for entry in runs {
        let run_dir = entry.path();
        let kind = entry
            .file_type()
            .map_err(|error| migration_startup_refusal(db_path, &run_dir, error))?;
        if kind.is_symlink() {
            return Err(migration_startup_refusal(
                db_path,
                &run_dir,
                "a recovery run is a symlink",
            ));
        }
        if kind.is_dir() {
            observed.runs.push(run_dir);
        }
    }
    Ok(observed)
}

#[derive(PartialEq, Eq)]
struct MigrationReceiptGeneration {
    directories: MigrationReceiptDirectories,
    receipts: Vec<(PathBuf, String)>,
}

fn migration_receipt_generation(
    beads_dir: &Path,
    db_path: &Path,
) -> Result<MigrationReceiptGeneration> {
    let directories = migration_receipt_directories(beads_dir, db_path)?;
    let mut receipts = Vec::new();
    for run_dir in &directories.runs {
        for name in MIGRATION_RECEIPT_NAMES {
            let path = run_dir.join(name);
            let observed = (|| {
                if secure_file_metadata(&path)?.is_some() {
                    receipts.push((path.clone(), file_sha256(&path)?));
                }
                Ok(())
            })();
            observed
                .map_err(|error: BeadsError| migration_startup_refusal(db_path, run_dir, error))?;
        }
    }
    Ok(MigrationReceiptGeneration {
        directories,
        receipts,
    })
}

fn completed_migration_receipt_generation(
    beads_dir: &Path,
    db_path: &Path,
) -> Result<MigrationReceiptGeneration> {
    let before = migration_receipt_generation(beads_dir, db_path)?;
    refuse_incomplete_database_transition(beads_dir, db_path)?;
    let after = migration_receipt_generation(beads_dir, db_path)?;
    require_unchanged_migration_receipt_generation(beads_dir, db_path, &before, &after)?;
    Ok(after)
}

fn require_unchanged_migration_receipt_generation(
    beads_dir: &Path,
    db_path: &Path,
    before: &MigrationReceiptGeneration,
    after: &MigrationReceiptGeneration,
) -> Result<()> {
    if before != after {
        return Err(migration_startup_refusal(
            db_path,
            &migration_runs_root(beads_dir),
            "schema-migration receipts changed during private observation; retry after the \
             explicit migration or undo has completed",
        ));
    }
    Ok(())
}

fn migration_startup_refusal(
    db_path: &Path,
    run_dir: &Path,
    reason: impl std::fmt::Display,
) -> BeadsError {
    BeadsError::SyncConflict {
        message: format!(
            "Refusing database startup for {} because schema-migration state in {} is \
             incomplete or unverifiable: {reason}. Preserve the database and recovery files; \
             resume the explicit migration before ordinary database operations",
            db_path.display(),
            run_dir.display(),
        ),
    }
}

#[derive(Deserialize)]
struct MigrationReceiptRoute {
    database_path: String,
}

fn migration_receipt_matches_route(recorded: &str, requested: &Path) -> Result<bool> {
    let path = Path::new(recorded);
    path.file_name().ok_or_else(|| {
        BeadsError::internal("schema-migration receipt omits its database filename")
    })?;
    match crate::sync::canonical_database_authority_path(path) {
        Ok(resolved) => Ok(resolved == requested),
        Err(error) => {
            // A missing live main can itself be an interrupted replacement.
            // A foreign route whose parent no longer exists cannot alias this
            // requested database, and must not strand an unrelated tracker.
            // Use the exact writer-authority resolver for all resolvable
            // paths, including Windows extended and relative path spellings.
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            if matches!(
                fs::metadata(parent),
                Err(ref missing) if missing.kind() == std::io::ErrorKind::NotFound
            ) {
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

/// The newest schema a writer without the commit-ready marker could target.
/// The marker arrived while schema 17 was current; every later writer
/// records it before installing.
const LAST_SCHEMA_BEFORE_COMMIT_READY_MARKER: u32 = 17;

/// Whether `run_dir` holds a migration completed by a writer from before the
/// commit-ready marker: `prepared.json` and an attested `applied.json` for
/// this database, targeting schema 17 or earlier, and nothing else (#663).
/// Any other shape returns `false` and keeps the ordinary marker
/// requirement. A historical pair whose receipt chain fails verification is
/// an error, never an admission. Receipts are only read.
fn pre_marker_run_completed(
    present: &[(&str, PathBuf)],
    requested: &Path,
    run_dir: &Path,
) -> Result<bool> {
    if present.len() != 1 || present[0].0 != "applied.json" {
        return Ok(false);
    }
    let applied: AppliedMigrationReceipt = read_json(&run_dir.join("applied.json"))?;
    if applied.forecast.to_version > LAST_SCHEMA_BEFORE_COMMIT_READY_MARKER || !applied.attested {
        return Ok(false);
    }
    if !migration_receipt_matches_route(&applied.database_path, requested)? {
        return Ok(false);
    }
    let run_id = run_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| BeadsError::internal("schema-migration run directory has no name"))?;
    let args = DoctorMigrateSchemaUndoArgs {
        run_id: run_id.to_owned(),
        dry_run: false,
        json: false,
    };
    validate_applied_receipt_against_prepared(
        &applied,
        &args,
        Path::new(&applied.database_path),
        run_dir,
    )?;
    Ok(true)
}

#[allow(clippy::too_many_lines)]
fn require_completed_migration_run(
    beads_dir: &Path,
    requested: &Path,
    run_dir: &Path,
) -> Result<()> {
    let mut present = Vec::new();
    for name in [
        "commit-ready.json",
        "applied.json",
        "undo-prepared.json",
        "undone.json",
        "failed.json",
        "preinstall-restored.json",
    ] {
        let path = run_dir.join(name);
        if secure_file_metadata(&path)?.is_some() {
            present.push((name, path));
        }
    }
    // prepared.json alone cannot authorize a live-family move. An apply that
    // failed before commit-ready also leaves the original family untouched.
    if present.iter().all(|(name, _)| *name == "failed.json") {
        return Ok(());
    }
    let mut matches_route = false;
    for (_, path) in &present {
        let route: MigrationReceiptRoute = read_json(path)?;
        matches_route |= migration_receipt_matches_route(&route.database_path, requested)?;
    }
    if !matches_route {
        return Ok(());
    }
    let has = |name| present.iter().any(|(observed, _)| *observed == name);
    if !has("commit-ready.json") && pre_marker_run_completed(&present, requested, run_dir)? {
        return Ok(());
    }
    let marker: CommitReadyMigrationReceipt = read_json(&run_dir.join("commit-ready.json"))?;
    validate_commit_ready_marker(&marker, run_dir)?;
    if !migration_receipt_matches_route(&marker.database_path, requested)? {
        return Err(BeadsError::internal(
            "schema-migration receipts name different database routes",
        ));
    }
    if has("preinstall-restored.json") {
        let restored = read_json(&run_dir.join("preinstall-restored.json"))?;
        validate_preinstall_restored_marker(&restored, &marker, run_dir)?;
        return Ok(());
    }
    let stored_path = Path::new(&marker.database_path);
    let args = DoctorMigrateSchemaUndoArgs {
        run_id: marker.run_id.clone(),
        dry_run: false,
        json: false,
    };
    let applied = if has("applied.json") {
        let applied: AppliedMigrationReceipt = read_json(&run_dir.join("applied.json"))?;
        validate_applied_receipt_for_path(&applied, &args, stored_path, run_dir)?;
        Some(applied)
    } else {
        None
    };
    let failed = if has("failed.json") {
        let failed: FailedMigrationReceipt = read_json(&run_dir.join("failed.json"))?;
        validate_failed_against_commit_ready(&failed, &marker, run_dir)?;
        Some(failed)
    } else {
        None
    };
    let prepared_undo = if has("undo-prepared.json") {
        let receipt: UndoReceipt = read_json(&run_dir.join("undo-prepared.json"))?;
        let applied = applied.as_ref().ok_or_else(|| {
            BeadsError::internal("prepared schema-migration undo has no applied receipt")
        })?;
        validate_prepared_undo_receipt_for_path(
            &receipt,
            &args,
            stored_path,
            run_dir,
            &file_sha256(&run_dir.join("applied.json"))?,
            applied,
        )?;
        Some(receipt)
    } else {
        None
    };
    if has("undone.json") {
        let completed: UndoReceipt = read_json(&run_dir.join("undone.json"))?;
        validate_completed_undo_receipt_chain(&completed, &args, beads_dir, stored_path)?;
        if let Some(prepared) = prepared_undo
            && (prepared.quarantine_path != completed.quarantine_path
                || prepared.raw_live_before_undo != completed.raw_live_before_undo
                || prepared.logical_live_before_undo != completed.logical_live_before_undo)
        {
            return Err(BeadsError::internal(
                "completed schema-migration undo does not match its prepared family",
            ));
        }
        return Ok(());
    }
    if prepared_undo.is_some() || applied.as_ref().is_some_and(|applied| !applied.attested) {
        return Err(BeadsError::internal(format!(
            "schema migration run {} requires explicit undo completion; run \
             `br doctor migrate-schema undo {}`",
            marker.run_id, marker.run_id,
        )));
    }
    if applied.is_some() {
        return Ok(());
    }
    if failed.as_ref().is_some_and(|failed| {
        failed.raw_observed_after_failure.as_ref() == Some(&marker.raw_before)
    }) {
        // A pre-install retry keeps its original commit-ready and failed
        // receipts, then creates a new run. The exact restored raw attestation
        // terminates that old intent; it must not fence later successful work.
        return Ok(());
    }
    Err(BeadsError::internal(format!(
        "schema migration run {} has an unfinished apply; run \
         `br doctor migrate-schema apply --plan-token {}`",
        marker.run_id, marker.plan_token,
    )))
}

/// Execute `br doctor migrate-schema ...`.
///
/// # Errors
///
/// Returns a fail-closed diagnostic when authority, plan-token, recovery
/// bundle, migration, or restore verification fails.
pub fn execute(
    args: &DoctorMigrateSchemaArgs,
    cli: &config::CliOverrides,
    _ctx: &OutputContext,
) -> Result<()> {
    match &args.command {
        DoctorMigrateSchemaCommand::Plan(plan) => {
            let paths = resolve_preview_paths(cli)?;
            execute_plan(plan, &paths.beads_dir, &paths.db_path)
        }
        DoctorMigrateSchemaCommand::Undo(undo) if undo.dry_run => {
            let paths = resolve_preview_paths(cli)?;
            execute_undo_preview(undo, &paths.beads_dir, &paths.db_path)
        }
        DoctorMigrateSchemaCommand::Heal(heal) if heal.dry_run => {
            let paths = resolve_preview_paths(cli)?;
            super::schema_heal::execute_heal_preview(heal, &paths)
        }
        DoctorMigrateSchemaCommand::Recover(recover) => {
            let migration = resolve_context(cli)?;
            refuse_incomplete_database_transition(&migration.beads_dir, &migration.db_path)?;
            execute_recover(recover, &migration)
        }
        DoctorMigrateSchemaCommand::Apply(apply) => execute_apply(apply, &resolve_context(cli)?),
        DoctorMigrateSchemaCommand::Undo(undo) => execute_undo(undo, &resolve_context(cli)?),
        DoctorMigrateSchemaCommand::Heal(heal) => {
            let migration = resolve_context(cli)?;
            refuse_incomplete_database_transition(&migration.beads_dir, &migration.db_path)?;
            super::schema_heal::execute_heal(
                heal,
                cli,
                &migration.beads_dir,
                &migration.write_authority,
            )
        }
    }
}

fn resolve_preview_paths(cli: &config::CliOverrides) -> Result<config::ConfigPaths> {
    let beads_dir =
        config::discover_optional_beads_dir_with_cli(cli)?.ok_or(BeadsError::NotInitialized)?;
    config::resolve_paths(&beads_dir, cli.db.as_ref())
}

fn resolve_context(cli: &config::CliOverrides) -> Result<MigrationContext> {
    let beads_dir =
        config::discover_optional_beads_dir_with_cli(cli)?.ok_or(BeadsError::NotInitialized)?;
    let paths = config::resolve_paths(&beads_dir, cli.db.as_ref())?;
    let write_authority = if let Some(authority) =
        cli.database_family_write_authority_for(&beads_dir, &paths.db_path)
    {
        authority.verify_database_authority()?;
        Arc::clone(authority)
    } else {
        let lock_dir = config::workspace_write_lock_dir(&beads_dir, &paths.db_path);
        Arc::new(
            crate::sync::blocking_database_family_write_lock_with_timeout(
                &lock_dir,
                &paths.db_path,
                cli.lock_timeout,
            )?,
        )
    };
    write_authority.verify_database_authority()?;
    Ok(MigrationContext {
        beads_dir,
        db_path: paths.db_path,
        write_authority,
    })
}

fn migration_file_identity(path: &Path) -> Result<fsqlite_vfs::FileIdentity> {
    let metadata = secure_file_metadata(path)?
        .ok_or_else(|| BeadsError::internal("schema-migration database disappeared"))?;
    let retained = File::open(path)?;
    if !same_file_identity(&metadata, &retained.metadata()?) {
        return Err(BeadsError::SyncConflict {
            message: "Schema-migration database changed before exclusion could bind its identity"
                .to_owned(),
        });
    }
    fsqlite_vfs::FileIdentity::from_file(&retained)?
        .ok_or_else(|| BeadsError::internal("schema-migration database identity is unavailable"))
}

fn exclude_migration_openers(migration: &MigrationContext) -> Result<DatabaseReplacementExclusion> {
    migration.write_authority.verify_database_authority()?;
    let exclusion = DatabaseReplacementExclusion::acquire(
        &migration.db_path,
        migration_file_identity(&migration.db_path)?,
    )?;
    migration.write_authority.verify_database_authority()?;
    Ok(exclusion)
}

fn retain_migration_candidate(
    exclusion: &mut DatabaseReplacementExclusion,
    candidate: &Path,
) -> Result<()> {
    exclusion.retain_candidate(candidate, migration_file_identity(candidate)?)
}

fn verify_excluded_migration_path(
    exclusion: &DatabaseReplacementExclusion,
    path: &Path,
) -> Result<()> {
    exclusion.verify_path(path, migration_file_identity(path)?)
}

fn execute_plan(
    args: &DoctorMigrateSchemaPlanArgs,
    beads_dir: &Path,
    db_path: &Path,
) -> Result<()> {
    let plan = with_database_transition_observation(beads_dir, db_path, || {
        build_observational_plan(db_path)
    })?;
    emit_plan(&plan, args.json)?;
    Ok(())
}

/// Keep engine opens, reader marks, and namespace registration away from the
/// original family. The snapshot helper retains source identities and proves
/// a coherent copy; the additional comparison binds its bytes to the raw
/// original witness reported by the preview, including original permissions.
fn with_migration_read_snapshot<T>(
    db_path: &Path,
    read: impl FnOnce(&Path, &RawFamilyWitness) -> Result<T>,
) -> Result<T> {
    refuse_non_regular_component(db_path)?;
    let raw = raw_family_witness(db_path)?;
    let directory = tempfile::Builder::new()
        .prefix("schema-migration-read-")
        .tempdir()?;
    let database_name = db_path
        .file_name()
        .ok_or_else(|| BeadsError::internal("migration snapshot has no database filename"))?;
    let snapshot = directory.path().join(database_name);
    crate::storage::sqlite::copy_database_family_read_snapshot(db_path, &snapshot)?;
    verify_backup_family(&snapshot, directory.path(), &raw)?;
    // The source namespace stays excluded during apply/undo. Validate and
    // rebind only its copied ledger, so private engine reads neither conflict
    // with our native locks nor hide unfinished namespace transitions.
    #[cfg(any(unix, windows))]
    crate::storage::sqlite::admit_private_database_namespace(&directory, database_name)?;
    read(&snapshot, &raw)
}

pub(super) fn build_observational_plan(db_path: &Path) -> Result<MigrationPlanReceipt> {
    with_observational_plan(db_path, |_, plan| plan)
}

/// Plan and heal preview inspect the same private generation and return the
/// real database identity, rather than issuing tokens for a temporary path.
pub(super) fn with_observational_plan<T>(
    db_path: &Path,
    inspect: impl FnOnce(&Path, Result<MigrationPlanReceipt>) -> Result<T>,
) -> Result<T> {
    with_migration_read_snapshot(db_path, |snapshot, raw| {
        let plan = build_plan(snapshot).and_then(|mut plan| {
            plan.database_path = db_path.display().to_string();
            plan.raw_witness = raw.clone();
            if let Some(forecast) = plan.forecast.as_ref() {
                let token =
                    compute_plan_token(&plan.database_path, &plan.logical_witness, forecast)?;
                plan.apply_command = Some(format!(
                    "br doctor migrate-schema apply --plan-token {token}"
                ));
                plan.plan_token = Some(token);
            }
            Ok(plan)
        });
        inspect(snapshot, plan)
    })
}

#[derive(Debug, Serialize)]
struct EngineRecoveryReceipt {
    schema_version: &'static str,
    database_path: String,
    backup_path: String,
    /// What `backup_path` holds: the complete family, or only the WAL index
    /// when that was all recovery had to rebuild (see
    /// `index_only_recovery_applies`).
    backup_scope: &'static str,
    stage: String,
    raw_before: RawFamilyWitness,
    raw_after: Option<RawFamilyWitness>,
    logical_after: Option<LogicalDatabaseWitness>,
    /// Set when the database already had corrupt secondary indexes: the
    /// recovered family is byte-for-byte the durable pre-state, and a private
    /// rehearsal proved `br doctor --repair-indexes` clears it (GH #523).
    #[serde(skip_serializing_if = "Option::is_none")]
    index_corruption: Option<IndexCorruptionFinding>,
    error: Option<String>,
    /// Contention is a property of live openers, not of these retained bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_kind: Option<RecoveryFailureKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum RecoveryFailureKind {
    TransientContention,
    FailClosed,
}

impl RecoveryFailureKind {
    fn for_error(stage: &str, error: &BeadsError) -> Self {
        // BusyRecovery in the private rehearsal can describe a deterministic
        // admission failure. Only contention while opening the verified live
        // family is eligible for another automatic attempt (GH #532).
        if stage == "live-recovery" && live_recovery_contention(error) {
            Self::TransientContention
        } else {
            Self::FailClosed
        }
    }

    const fn retry_hint(self) -> &'static str {
        match self {
            Self::TransientContention => {
                "; transient contention: close other database readers/openers and retry this command"
            }
            Self::FailClosed => "",
        }
    }
}

const fn engine_recovery_contention(error: &fsqlite_error::FrankenError) -> bool {
    matches!(
        error,
        fsqlite_error::FrankenError::Busy
            | fsqlite_error::FrankenError::BusyRecovery
            | fsqlite_error::FrankenError::DatabaseLocked { .. }
    )
}

fn live_recovery_contention(error: &BeadsError) -> bool {
    match error {
        BeadsError::Database(error) => engine_recovery_contention(error),
        BeadsError::DatabaseLocked { .. } => true,
        // Unwrap only the transparent context wrapper, not errors indicating
        // an indeterminate/committed outcome that happen to contain BUSY.
        BeadsError::WithContext { source, .. } => {
            source
                .downcast_ref::<BeadsError>()
                .is_some_and(live_recovery_contention)
                || source
                    .downcast_ref::<fsqlite_error::FrankenError>()
                    .is_some_and(engine_recovery_contention)
        }
        _ => false,
    }
}

/// Integrity damage that predates WAL-index recovery and that rebuilding the
/// user indexes repairs without changing the schema or any row (GH #523).
#[derive(Debug, Clone, Serialize)]
struct IndexCorruptionFinding {
    /// `PRAGMA integrity_check` output of the recovered family.
    integrity_check: String,
    /// The command that repairs it.
    remediation: &'static str,
    /// The diagnostics show index entries whose table row is missing. The
    /// rebuild cannot tell a stale index entry from a row lost out of its
    /// table: it drops the entry either way, so the operator should check
    /// the JSONL export for the missing records first.
    index_entries_without_table_rows: bool,
}

impl IndexCorruptionFinding {
    const REMEDIATION: &'static str = "br doctor --repair-indexes";

    /// One-line summary for operator-facing messages.
    fn summary(&self) -> String {
        integrity_summary(&self.integrity_check)
    }

    /// Operator warning for [`Self::index_entries_without_table_rows`].
    const MISSING_ROWS_WARNING: &'static str = "Some index entries point at rows that are \
         missing from their table, so rows may have been lost from the table itself; \
         rebuilding the indexes drops those entries. Before running it, check issues.jsonl for \
         the missing records (the complete pre-recovery family is retained).";
}

/// Whether integrity diagnostics report index entries that have no table
/// row: an index with more entries than its table requires, or a stale
/// rowid. Rebuilding the indexes makes them agree with the table, so these
/// entries are the only evidence of a row lost from the table (GH #523).
fn integrity_reports_index_entries_without_table_rows(integrity_check: &str) -> bool {
    integrity_check.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        if lower.contains("no matching table row") {
            return true;
        }
        // "index `i` contains N entries but table `t` requires exactly M"
        let count_after = |marker: &str| {
            lower.find(marker).and_then(|start| {
                lower[start + marker.len()..]
                    .split_whitespace()
                    .next()
                    .and_then(|number| number.parse::<u64>().ok())
            })
        };
        matches!(
            (count_after(" contains "), count_after(" requires exactly ")),
            (Some(entries), Some(required)) if entries > required
        )
    })
}

/// What WAL-index recovery does when the recovered family's integrity check
/// fails only because of secondary-index damage that predates the recovery
/// (GH #523). Damage anywhere else always fails recovery closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreexistingIndexCorruption {
    /// Leave the live family untouched and fail naming the recovery path.
    /// Automatic startup recovery uses this, so ordinary commands never run
    /// against indexes known to be broken.
    Refuse,
    /// Restore engine admission (the durable bytes are unchanged) and report
    /// the damage in the receipt. Explicit `migrate-schema recover` uses
    /// this, so the damage can never lock the operator out of
    /// `br doctor --repair-indexes`, which needs an admitted engine.
    Admit,
}

/// Recovery is deliberately explicit: planning must never bootstrap a writer.
/// Rehearse on a complete private copy and refuse recovery that changes the
/// main image, WAL, or rollback journal before admitting any live engine open.
fn execute_recover(
    args: &DoctorMigrateSchemaRecoverArgs,
    migration: &MigrationContext,
) -> Result<()> {
    let receipt =
        recover_engine_admission_with_lease(migration, false, PreexistingIndexCorruption::Admit)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&receipt)?);
    } else {
        println!(
            "Recovered engine read admission for {}",
            receipt.database_path
        );
        if receipt.backup_scope == RECOVERY_BACKUP_WAL_INDEX_ONLY {
            println!(
                "Only the WAL index needed rebuilding; the main database and WAL were unchanged. \
                 Pre-recovery index retained at {}",
                receipt.backup_path
            );
        } else {
            println!("Pre-recovery family retained at {}", receipt.backup_path);
        }
        if let Some(finding) = &receipt.index_corruption {
            println!(
                "The database already had corrupt indexes ({}). A private rehearsal showed that \
                 rebuilding them repairs it without changing any row. Run `{}` next; it keeps a \
                 pre-repair snapshot.",
                finding.summary(),
                finding.remediation
            );
            if finding.index_entries_without_table_rows {
                println!("{}", IndexCorruptionFinding::MISSING_ROWS_WARNING);
            }
        } else {
            println!("Run `br doctor migrate-schema plan` to review the schema migration.");
        }
    }
    Ok(())
}

/// Bytes in a SQLite WAL header. A WAL shorter than this cannot hold a frame.
const WAL_HEADER_BYTES: u64 = 32;

/// FrankenSQLite 0.4.12+ treats an existing zero-byte WAL as headerless and
/// requires its owner to bind a generation before a writable append. The
/// currently pinned 0.4.10 does not have that state: forcing zero-byte families
/// through writable recovery would regress them. Flip this only in the same
/// commit that moves the complete engine family to a release with headerless
/// WAL semantics.
const ENGINE_REQUIRES_HEADERLESS_WAL_GENERATION_BINDING: bool = false;

/// Whether an existing WAL family lacks its regenerable shared index.
/// This is only an advisory probe; recovery repeats it under family authority.
///
/// A torn WAL (shorter than its header) is not an index-recovery case: it holds
/// no frames, so there is no index to rebuild. [`torn_wal_present`] and
/// [`quarantine_torn_wal_for_startup`] handle it instead.
///
/// # Errors
/// Returns an error for unsafe paths or failed filesystem inspection.
pub fn missing_wal_index(db_path: &Path) -> Result<bool> {
    missing_wal_index_for_engine(
        db_path,
        crate::franken_sync::wal_index::STARTUP_WAL_INDEX_RECOVERY,
    )
}

/// [`missing_wal_index`] for the currently pinned engine behavior.
fn missing_wal_index_for_engine(db_path: &Path, engine_reads_on_disk_index: bool) -> Result<bool> {
    missing_wal_index_for_engine_capability(
        db_path,
        engine_reads_on_disk_index,
        ENGINE_REQUIRES_HEADERLESS_WAL_GENERATION_BINDING,
    )
}

/// Probe a concrete engine capability so the 0.4.10 locked lane and 0.4.12
/// candidate behavior are independently testable without pretending one
/// release has the other's writable-admission contract.
fn missing_wal_index_for_engine_capability(
    db_path: &Path,
    engine_reads_on_disk_index: bool,
    headerless_generation_binding_required: bool,
) -> Result<bool> {
    if !engine_reads_on_disk_index
        || secure_file_metadata(db_path)?.is_none()
        || secure_file_metadata(&family_component_path(db_path, "-shm"))?.is_some()
    {
        return Ok(false);
    }
    Ok(
        secure_file_metadata(&family_component_path(db_path, "-wal"))?.is_some_and(|metadata| {
            // Header-only and framed WALs already require an index on engines
            // that consume on-disk SHM. Zero bytes join that set only for the
            // headerless-WAL engine generation. Partial 1..31-byte WALs remain
            // the separate torn-WAL path and are never binding authority.
            metadata.len() >= WAL_HEADER_BYTES
                || (headerless_generation_binding_required && metadata.len() == 0)
        }),
    )
}

/// Whether the live WAL is torn: present, non-empty, and shorter than its
/// 32-byte header. SQLite reads such a WAL as containing no frames (a crash
/// before the header was fully written), so the main database file alone is
/// the complete committed state. An empty WAL is the normal post-truncate
/// state and is not torn.
///
/// # Errors
/// Returns an error for unsafe paths or failed filesystem inspection.
pub fn torn_wal_present(db_path: &Path) -> Result<bool> {
    if secure_file_metadata(db_path)?.is_none() {
        return Ok(false);
    }
    Ok(
        secure_file_metadata(&family_component_path(db_path, "-wal"))?
            .is_some_and(|metadata| is_torn_wal_length(metadata.len())),
    )
}

const fn is_torn_wal_length(length: u64) -> bool {
    length > 0 && length < WAL_HEADER_BYTES
}

/// A torn WAL moved out of the live family by [`quarantine_torn_wal_for_startup`].
#[derive(Debug, Clone)]
pub struct TornWalQuarantine {
    /// Size of the torn WAL, always below the 32-byte header size.
    pub wal_length: u64,
    /// Where the WAL (and its shared index, if one existed) now live.
    pub quarantined_paths: Vec<PathBuf>,
}

/// Move a torn WAL, and the shared index that described it, out of the live
/// database family before startup opens the database.
///
/// A WAL shorter than its header holds no committed frame, so nothing is lost:
/// the engine recreates both sidecars on the next write. The original bytes are
/// kept under `.br_recovery/` rather than deleted. This runs only under the
/// held database-family write authority and only as the verified sole opener;
/// with live peers it leaves the family untouched and returns `None`, so a
/// torn WAL can never lock the workspace by itself.
///
/// # Errors
/// Refuses mismatched authority, unsafe paths, or a failed verified rename.
pub fn quarantine_torn_wal_for_startup(
    _beads_dir: &Path,
    db_path: &Path,
    authority: &Arc<DatabaseFamilyWriteLock>,
) -> Result<Option<TornWalQuarantine>> {
    if crate::sync::database_write_authority_sha256(db_path)? != authority.authority_path_sha256() {
        return Err(BeadsError::SyncConflict {
            message: "Torn WAL quarantine path does not match the held database-family authority"
                .to_string(),
        });
    }
    authority.verify_database_authority()?;
    if !torn_wal_present(db_path)? {
        return Ok(None);
    }
    let mut lease = crate::sync::DatabaseOpenerLease::register(db_path)?;
    let Some(exclusive) = lease.try_exclusive() else {
        return Ok(None);
    };

    // The br opener lease excludes only cooperating br processes. A stock
    // SQLite reader or writer does not participate in it, and can finish a
    // WAL header between the advisory length check above and a sidecar rename.
    // Bind the live database identity and hold SQLite's native lock range plus
    // the FrankenSQLite namespace guard across the final check and quarantine.
    let result = (|| -> Result<Option<TornWalQuarantine>> {
        authority.verify_database_authority()?;
        let metadata = secure_file_metadata(db_path)?
            .ok_or_else(|| BeadsError::internal("torn-WAL database disappeared"))?;
        let retained = File::open(db_path)?;
        if !same_file_identity(&metadata, &retained.metadata()?) {
            return Err(BeadsError::internal(
                "torn-WAL database changed before identity binding",
            ));
        }
        let identity = fsqlite_vfs::FileIdentity::from_file(&retained)?
            .ok_or_else(|| BeadsError::internal("torn-WAL database identity is unavailable"))?;

        let excluded = crate::franken_sync::wal_index::with_recovery_exclusion(
            db_path,
            identity,
            || -> Result<Option<TornWalQuarantine>> {
                authority.verify_database_authority()?;
                let wal_path = family_component_path(db_path, "-wal");
                // Re-read while external SQLite openers are excluded. If a
                // writer completed the header before exclusion was acquired,
                // this is no longer a torn-WAL incident and nothing moves.
                let Some(metadata) = secure_file_metadata(&wal_path)? else {
                    return Ok(None);
                };
                let wal_length = metadata.len();
                if !is_torn_wal_length(wal_length) {
                    return Ok(None);
                }
                let recovery_dir = recovery_artifacts_dir(db_path)?;
                let quarantined_paths = config::quarantine_database_artifacts(
                    db_path,
                    &recovery_dir,
                    [wal_path, family_component_path(db_path, "-shm")],
                    "truncated-wal",
                )?;
                authority.verify_database_authority()?;
                Ok(Some(TornWalQuarantine {
                    wal_length,
                    quarantined_paths,
                }))
            },
        );

        match excluded {
            Ok(quarantine) => quarantine,
            // A live external SQLite user is not authority to rename either
            // sidecar. Preserve the family and let normal startup contend/read
            // exactly as it would have without quarantine.
            Err(error) if engine_recovery_contention(&error) => Ok(None),
            Err(error) => Err(BeadsError::Database(error)),
        }
    })();

    let released = lease.release_exclusive(exclusive);
    result.and_then(|quarantine| released.map(|()| quarantine))
}

/// Whether ordinary startup can enter WAL-index recovery for this family.
/// Always false where the engine never reads
/// the on-disk index (Windows): there is nothing to recover, and attempting it
/// would wedge every command on an unsupported quarantine (GH #520).
/// Also false on Unix targets without the quarantine primitive, where
/// entering recovery could only fail as unsupported.
///
/// # Errors
/// Returns an error for unsafe paths or failed filesystem inspection.
pub fn wal_index_needs_recovery(db_path: &Path) -> Result<bool> {
    wal_index_needs_recovery_for_engine(
        db_path,
        crate::franken_sync::wal_index::STARTUP_WAL_INDEX_RECOVERY,
    )
}

/// Whether the engine would need to recover this family's on-disk WAL index.
///
/// This read-only classification is independent of whether this platform can
/// execute Beads' verified quarantine procedure. Automatic import uses this
/// refusal gate on every native Unix target, including
/// those where [`wal_index_needs_recovery`] declines unsupported recovery.
/// Engines with a private in-memory index still have no live index to repair.
///
/// # Errors
/// Returns an error for unsafe paths or failed filesystem inspection.
pub(crate) fn engine_wal_index_needs_recovery(db_path: &Path) -> Result<bool> {
    wal_index_needs_recovery_for_engine(
        db_path,
        crate::franken_sync::wal_index::ENGINE_READS_ON_DISK_WAL_INDEX,
    )
}

fn wal_index_needs_recovery_for_engine(
    db_path: &Path,
    engine_reads_on_disk_index: bool,
) -> Result<bool> {
    Ok(
        missing_wal_index_for_engine(db_path, engine_reads_on_disk_index)?
            || crate::franken_sync::wal_index::poisoned_index_present_for_engine(
                db_path,
                engine_reads_on_disk_index,
            )?
            // An index left by an engine that never maintained it (br 0.6.0),
            // or one describing another WAL generation (GH #521).
            || crate::franken_sync::wal_index::stale_index_present_for_engine(
                db_path,
                engine_reads_on_disk_index,
            )?,
    )
}

/// Restore a missing index before startup inspects the actual pending receipt.
/// Main/WAL/journal bytes are preserved; this never imports or migrates data.
///
/// # Errors
/// Refuses changed authority, peer openers, invalid WALs, or recovery whose
/// durable bytes and logical contents cannot be verified unchanged.
pub fn recover_wal_index_for_startup(
    beads_dir: &Path,
    db_path: &Path,
    authority: &Arc<DatabaseFamilyWriteLock>,
) -> Result<()> {
    if crate::sync::database_write_authority_sha256(db_path)? != authority.authority_path_sha256() {
        return Err(BeadsError::SyncConflict {
            message: "WAL index recovery path does not match the held database-family authority"
                .to_string(),
        });
    }
    authority.verify_database_authority()?;
    if !wal_index_needs_recovery(db_path)? {
        return Ok(());
    }
    // A frame-bearing WAL takes the complete-backup path: its committed frames
    // are recovered on a private copy and only a verified index is published.
    // Every automatic attempt retains its pre-state in a new `.br_recovery`
    // run (the complete family, unless only the index had to be rebuilt).
    // Content/verification failures over identical bytes must not accumulate
    // copies on every command. Live opener contention is not deterministic
    // over those bytes: retain its evidence, but allow the next command to
    // retry after the holder exits. Never retry a mutation within this call.
    let raw_before = recovery_family_witness(db_path)?;
    let recovery_dir = recovery_artifacts_dir(db_path)?;
    if let Some(prior) = prior_failed_recovery(&recovery_dir, &raw_before)? {
        return Err(BeadsError::SyncConflict {
            message: format!(
                "automatic WAL index recovery already failed for this exact database family \
                 at stage {} ({}); its pre-recovery state is retained at {}. The database was \
                 not copied again. Run `br doctor migrate-schema recover` to retry explicitly, \
                 or `br doctor` for diagnosis.",
                prior.stage,
                prior.error.as_deref().unwrap_or("no recorded error"),
                prior.backup_path
            ),
        });
    }
    let migration = MigrationContext {
        beads_dir: beads_dir.to_path_buf(),
        db_path: db_path.to_path_buf(),
        write_authority: Arc::clone(authority),
    };
    recover_engine_admission_with_lease(&migration, true, PreexistingIndexCorruption::Refuse)?;
    Ok(())
}

/// The fields of a `recovery-failed.json` receipt that identify its incident.
#[derive(Debug, Deserialize)]
struct PriorRecoveryFailure {
    backup_path: String,
    stage: String,
    raw_before: RawFamilyWitness,
    error: Option<String>,
    // Preserve presence as well as value: an unknown or null classification
    // must remain fail-closed, not fall back to the legacy text exception.
    #[serde(flatten)]
    details: serde_json::Map<String, serde_json::Value>,
}

impl PriorRecoveryFailure {
    fn is_transient_contention(&self) -> bool {
        if self.stage != "live-recovery"
            || self.details.get("schema_version").and_then(serde_json::Value::as_str)
                != Some("br.doctor.schema_migration.recovery.v1")
            || !matches!(
                self.details.get("backup_scope").and_then(serde_json::Value::as_str),
                Some(RECOVERY_BACKUP_WAL_INDEX_ONLY | RECOVERY_BACKUP_COMPLETE_FAMILY)
            )
            // Both fields were always serialized by 0.7.4. Missing fields are
            // not its exact receipt shape, and populated fields prove the open
            // succeeded: old receipts used live-recovery for verification too.
            || self.details.get("raw_after") != Some(&serde_json::Value::Null)
            || self.details.get("logical_after") != Some(&serde_json::Value::Null)
            || self.details.get("index_corruption").is_some_and(|value| !value.is_null())
        {
            return false;
        }
        match self.details.get("failure_kind") {
            Some(kind) => kind.as_str() == Some("transient-contention"),
            // Upgrade the exact receipts written by br 0.7.4, without
            // deleting/rewriting them or matching arbitrary "busy" substrings.
            None => matches!(
                self.error.as_deref(),
                Some(
                    "Database error: database is busy"
                        | "Database error: database is busy (recovery in progress)"
                )
            ),
        }
    }
}

/// Find an earlier failed recovery run whose pre-state is byte-identical
/// (same components, lengths, SHA-256 digests and modes) to `raw_before`.
fn prior_failed_recovery(
    beads_dir: &Path,
    raw_before: &RawFamilyWitness,
) -> Result<Option<PriorRecoveryFailure>> {
    let root = migration_runs_root(beads_dir);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        // Runs are directories; anything else in the root is not a receipt.
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let receipt_path = entry.path().join("recovery-failed.json");
        let bytes = match fs::read(&receipt_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        // A receipt this binary cannot parse is not evidence of the same
        // incident; ignore it rather than blocking recovery on it.
        let Ok(prior) = serde_json::from_slice::<PriorRecoveryFailure>(&bytes) else {
            continue;
        };
        if &prior.raw_before == raw_before && !prior.is_transient_contention() {
            // Keep scanning past retryable receipts: a separate genuine
            // failure for these same bytes must still block automatic repair.
            return Ok(Some(prior));
        }
    }
    Ok(None)
}

/// Evidence belongs to the selected database, not an ambient workspace.
/// Resolve relative selections once; do not rebind database write authority.
fn recovery_artifacts_dir(db_path: &Path) -> Result<PathBuf> {
    let parent = db_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(fs::canonicalize(parent)?)
}

fn recover_engine_admission_with_lease(
    migration: &MigrationContext,
    strict_wal: bool,
    policy: PreexistingIndexCorruption,
) -> Result<EngineRecoveryReceipt> {
    if crate::sync::database_write_authority_sha256(&migration.db_path)?
        != migration.write_authority.authority_path_sha256()
    {
        return Err(BeadsError::SyncConflict {
            message: "engine recovery path does not match the held database-family authority"
                .to_string(),
        });
    }
    migration.write_authority.verify_database_authority()?;
    // Only recovery's artifact scope changes. Keep the exact, already-bound
    // database authority; migration apply/undo/heal still use their own context.
    let recovery = MigrationContext {
        beads_dir: recovery_artifacts_dir(&migration.db_path)?,
        db_path: migration.db_path.clone(),
        write_authority: Arc::clone(&migration.write_authority),
    };
    let migration = &recovery;
    let mut lease = crate::sync::DatabaseOpenerLease::register(&migration.db_path)?;
    let exclusive = lease
        .try_exclusive()
        .ok_or_else(|| BeadsError::SyncConflict {
            message:
                "engine recovery requires a verified sole opener; close peer br processes and retry"
                    .to_string(),
        })?;
    let result = recover_engine_admission(migration, strict_wal, policy);
    let released = lease.release_exclusive(exclusive);
    result.and_then(|receipt| released.map(|()| receipt))
}

fn recovery_family_witness(path: &Path) -> Result<RawFamilyWitness> {
    raw_family_witness_for_suffixes(
        path,
        std::iter::once("").chain(config::db_sidecar_suffixes().copied()),
    )
}

fn require_recovery_payload_unchanged(
    before: &RawFamilyWitness,
    after: &RawFamilyWitness,
) -> Result<()> {
    for suffix in ["", "-wal", "-journal"] {
        if component_for_suffix(before, suffix)? != component_for_suffix(after, suffix)? {
            return Err(BeadsError::internal(format!(
                "engine admission recovery changed protected database component {suffix:?}; \
                 retained the complete pre-state and recovery evidence"
            )));
        }
    }
    Ok(())
}

/// Private backups may intentionally have stricter permissions than live
/// database files. Compare their payloads, not their copy-only modes.
/// Live before/after checks continue to compare complete witnesses.
fn recovery_component_payload_eq(left: &RawComponentWitness, right: &RawComponentWitness) -> bool {
    left.present == right.present && left.length == right.length && left.sha256 == right.sha256
}

fn sqlite_database_page_size(path: &Path) -> Result<u32> {
    let mut file = File::open(path)?;
    let mut header = [0_u8; 100];
    file.read_exact(&mut header)?;
    if &header[..16] != b"SQLite format 3\0" {
        return Err(BeadsError::internal(
            "frame-free recovery cannot verify the main database header",
        ));
    }
    let encoded = u16::from_be_bytes([header[16], header[17]]);
    let page_size = if encoded == 1 {
        65_536
    } else {
        u32::from(encoded)
    };
    if !(512..=65_536).contains(&page_size) || !page_size.is_power_of_two() {
        return Err(BeadsError::internal(
            "frame-free recovery observed an invalid main database page size",
        ));
    }
    Ok(page_size)
}

fn sqlite_wal_checksum(bytes: &[u8], mut state: [u32; 2], big_endian: bool) -> [u32; 2] {
    for pair in bytes.as_chunks::<8>().0 {
        let word = |slice: &[u8]| {
            let value: [u8; 4] = slice.try_into().expect("fixed-width WAL checksum word");
            if big_endian {
                u32::from_be_bytes(value)
            } else {
                u32::from_le_bytes(value)
            }
        };
        state[0] = state[0]
            .wrapping_add(word(&pair[..4]))
            .wrapping_add(state[1]);
        state[1] = state[1]
            .wrapping_add(word(&pair[4..]))
            .wrapping_add(state[0]);
    }
    state
}

fn validate_bound_wal_header(db_path: &Path, wal_path: &Path) -> Result<[u8; 32]> {
    let metadata = secure_file_metadata(wal_path)?
        .ok_or_else(|| BeadsError::internal("generation-bound WAL disappeared during recovery"))?;
    if metadata.len() != WAL_HEADER_BYTES {
        return Err(BeadsError::internal(
            "frame-free recovery requires exactly one 32-byte WAL header",
        ));
    }
    let mut file = File::open(wal_path)?;
    let mut header = [0_u8; 32];
    file.read_exact(&mut header)?;
    let magic = u32::from_be_bytes(header[..4].try_into().expect("WAL magic"));
    let version = u32::from_be_bytes(header[4..8].try_into().expect("WAL version"));
    let page_size = u32::from_be_bytes(header[8..12].try_into().expect("WAL page size"));
    let expected_page_size = sqlite_database_page_size(db_path)?;
    if !matches!(magic, 0x377f_0682 | 0x377f_0683)
        || version != 3_007_000
        || page_size != expected_page_size
    {
        return Err(BeadsError::internal(
            "private recovery produced an invalid or database-mismatched WAL header",
        ));
    }
    let big_endian = magic & 1 != 0;
    let expected = sqlite_wal_checksum(&header[..24], [0, 0], big_endian);
    let observed = [
        u32::from_be_bytes(header[24..28].try_into().expect("WAL checksum 1")),
        u32::from_be_bytes(header[28..32].try_into().expect("WAL checksum 2")),
    ];
    if expected != observed {
        return Err(BeadsError::internal(
            "private recovery produced a WAL header with an invalid checksum",
        ));
    }
    Ok(header)
}

/// Accept only byte preservation, except for the one #561 transition whose
/// absence of frames is independently provable: an existing zero-byte WAL may
/// gain exactly one valid header for this database. Main and rollback-journal
/// payloads remain byte-identical. A missing WAL, partial header, header reset,
/// any trailing byte/frame, or malformed header stays fail-closed.
fn require_private_recovery_payload_compatible(
    private_db: &Path,
    before: &RawFamilyWitness,
    private: &RawFamilyWitness,
) -> Result<Option<RawComponentWitness>> {
    for suffix in ["", "-journal"] {
        let expected = component_for_suffix(before, suffix)?;
        let observed = component_for_suffix(private, suffix)?;
        if !recovery_component_payload_eq(expected, observed) {
            return Err(BeadsError::internal(format!(
                "private recovery changed protected database component {suffix:?}; \
                 refusing index publication"
            )));
        }
    }

    let expected_wal = component_for_suffix(before, "-wal")?;
    let observed_wal = component_for_suffix(private, "-wal")?;
    if recovery_component_payload_eq(expected_wal, observed_wal) {
        return Ok(None);
    }
    if !(expected_wal.present
        && expected_wal.length == Some(0)
        && observed_wal.present
        && observed_wal.length == Some(WAL_HEADER_BYTES))
    {
        return Err(BeadsError::internal(
            "private recovery changed the WAL outside the verified zero-byte-to-header transition",
        ));
    }
    validate_bound_wal_header(private_db, &family_component_path(private_db, "-wal"))?;
    let mut witness = observed_wal.clone();
    witness.unix_mode = expected_wal.unix_mode;
    Ok(Some(witness))
}

/// A private recovery whose index does not expose exactly the WAL's committed
/// frames is a conflict, never authority to rebuild from JSONL. The verified
/// bytes must be the witnessed `index`, which is what install copies.
fn verify_private_index_covers_committed_wal(
    probe_db: &Path,
    index: &RawComponentWitness,
) -> Result<()> {
    let conflict = |reason: String| BeadsError::SyncConflict {
        message: format!(
            "private recovery did not produce a WAL index for exactly the committed WAL \
             frames; nothing was published: {reason}"
        ),
    };
    let verified = crate::franken_sync::wal_index::verify_recovered_index(probe_db)
        .map_err(|error| conflict(error.to_string()))?;
    if index.sha256.as_deref() != Some(verified.as_str()) {
        return Err(conflict(
            "the verified WAL index is not the witnessed one".to_string(),
        ));
    }
    Ok(())
}

/// Recover the engine admission of `path`. With `authority` (a live family),
/// recovery runs on a private copy and only a verified index is published;
/// without it, `path` must itself be a disposable private copy.
fn recover_existing_family(
    path: &Path,
    authority: Option<&DatabaseFamilyWriteLock>,
    mut live_stage: Option<&mut String>,
) -> Result<()> {
    if let Some(authority) = authority {
        return recover_live_index_from_private_copy(path, authority, live_stage);
    }
    let metadata = secure_file_metadata(path)?
        .ok_or_else(|| BeadsError::internal("recovery database disappeared"))?;
    let retained = File::open(path)?;
    if !same_file_identity(&metadata, &retained.metadata()?) {
        return Err(BeadsError::internal(
            "recovery database changed before identity binding",
        ));
    }
    let identity = fsqlite_vfs::FileIdentity::from_file(&retained)?
        .ok_or_else(|| BeadsError::internal("recovery database identity is unavailable"))?;
    // Verify the leased live generation after capturing the descriptor, so a
    // replacement before capture cannot become the engine's accepted identity.
    if let Some(authority) = authority {
        authority.verify_database_authority()?;
    }
    // Only the identity-bound opener may report retryable live contention.
    // Binding failures above, and close/verification failures below, remain
    // fail-closed even if their sources contain a typed busy error.
    if let Some(stage) = live_stage.as_deref_mut() {
        *stage = "live-recovery".to_string();
    }
    let conn = Connection::open_existing_with_expected_identity(
        path.to_string_lossy().into_owned(),
        identity,
    )?;
    if let Some(stage) = live_stage {
        *stage = "live-verification".to_string();
    }
    close_connection(conn)?;
    // Keep the identity descriptor alive through engine close.
    if !same_file_identity(&retained.metadata()?, &fs::symlink_metadata(path)?) {
        return Err(BeadsError::internal(
            "recovery database identity changed during open",
        ));
    }
    Ok(())
}

/// Rehearse writable recovery against a disposable complete family copy, then
/// publish only the verified derived WAL index to the live database.
fn recover_live_index_from_private_copy(
    db_path: &Path,
    authority: &DatabaseFamilyWriteLock,
    mut live_stage: Option<&mut String>,
) -> Result<()> {
    authority.verify_database_authority()?;
    let raw_before = recovery_family_witness(db_path)?;
    let scratch_root = recovery_artifacts_dir(db_path)?.join(".br_recovery");
    fs::create_dir_all(&scratch_root)?;
    let scratch = tempfile::Builder::new()
        .prefix("index-rehearsal-")
        .tempdir_in(&scratch_root)?;
    let probe_db = backup_component_path(scratch.path(), db_path, "")?;
    let operation = (|| -> Result<()> {
        copy_family_to_backup(db_path, scratch.path(), &raw_before)?;
        verify_backup_family(db_path, scratch.path(), &raw_before)?;
        if let Some(stage) = live_stage.as_deref_mut() {
            *stage = "private-recovery".to_string();
        }
        let probe_before = recovery_family_witness(&probe_db)?;
        recover_existing_family(&probe_db, None, None)?;
        let probe_after = recovery_family_witness(&probe_db)?;
        require_private_recovery_payload_compatible(&probe_db, &probe_before, &probe_after)?;
        let _logical = logical_witness(&probe_db)?;
        publish_recovered_index(
            db_path,
            &probe_db,
            &raw_before,
            authority,
            live_stage.as_deref_mut(),
        )
    })();
    if let Err(error) = operation {
        if live_stage
            .as_deref()
            .is_some_and(|stage| stage == "live-recovery")
            && live_recovery_contention(&error)
        {
            return Err(error);
        }
        let evidence = scratch.keep();
        return Err(BeadsError::WithContext {
            context: format!("private index rehearsal retained at {}", evidence.display()),
            source: Box::new(error),
        });
    }
    Ok(())
}

fn publish_recovered_index(
    db_path: &Path,
    probe_db: &Path,
    expected: &RawFamilyWitness,
    authority: &DatabaseFamilyWriteLock,
    live_stage: Option<&mut String>,
) -> Result<()> {
    let probe_after = recovery_family_witness(probe_db)?;
    let bound_wal = require_private_recovery_payload_compatible(probe_db, expected, &probe_after)?;
    if !crate::franken_sync::wal_index::ENGINE_READS_ON_DISK_WAL_INDEX {
        authority.verify_database_authority()?;
        if &recovery_family_witness(db_path)? != expected {
            return Err(BeadsError::internal(
                "database family changed before recovery verification",
            ));
        }
        return Ok(());
    }
    let mut index = component_for_suffix(&probe_after, "-shm")?.clone();
    if !index.present {
        return Err(BeadsError::internal(
            "private recovery produced no WAL index to install",
        ));
    }
    // The live WAL is byte-identical to the private one (checked above and
    // again under exclusion), so an index that exposes exactly the private
    // WAL's committed frames exposes exactly the live WAL's.
    if component_for_suffix(expected, "-wal")?
        .length
        .is_some_and(|length| length > WAL_HEADER_BYTES)
    {
        verify_private_index_covers_committed_wal(probe_db, &index)?;
    }
    if let Some(mode) = component_for_suffix(expected, "-shm")?.unix_mode {
        index.unix_mode = Some(mode);
    }
    let bound_wal = bound_wal
        .as_ref()
        .map(|witness| (family_component_path(probe_db, "-wal"), witness));
    install_recovery_index(
        db_path,
        &family_component_path(probe_db, "-shm"),
        &index,
        bound_wal.as_ref(),
        expected,
        authority,
        live_stage,
    )
}

/// Engine namespace coordination sidecars. They hold no database content, and
/// installing a recovered index creates them itself when it takes the engine
/// exclusion, so the family comparisons at `live-index-install` leave them out.
/// Every other component, the main file and the WAL included, is compared.
/// Kept as a literal so the exclusion cannot widen silently; a test pins it to
/// `config::FSQLITE_NAMESPACE_SIDECAR_SUFFIXES`.
const NAMESPACE_COORDINATION_SUFFIXES: [&str; 2] = ["-fsqlite-ns-gate", "-fsqlite-ns-use"];

/// Whether `observed` matches `expected` in every component except the
/// namespace coordination sidecars.
fn family_matches_outside_namespace_coordination(
    expected: &RawFamilyWitness,
    observed: &RawFamilyWitness,
) -> bool {
    let content =
        |component: &&RawComponentWitness| !is_namespace_coordination_suffix(&component.suffix);
    expected
        .components
        .iter()
        .filter(content)
        .eq(observed.components.iter().filter(content))
}

fn is_namespace_coordination_suffix(suffix: &str) -> bool {
    NAMESPACE_COORDINATION_SUFFIXES.contains(&suffix)
}

fn install_recovery_index(
    db_path: &Path,
    retained_index: &Path,
    index: &RawComponentWitness,
    bound_wal: Option<&(PathBuf, &RawComponentWitness)>,
    expected: &RawFamilyWitness,
    authority: &DatabaseFamilyWriteLock,
    mut live_stage: Option<&mut String>,
) -> Result<()> {
    authority.verify_database_authority()?;
    let metadata = secure_file_metadata(db_path)?
        .ok_or_else(|| BeadsError::internal("recovery database disappeared"))?;
    let retained = File::open(db_path)?;
    if !same_file_identity(&metadata, &retained.metadata()?) {
        return Err(BeadsError::internal(
            "recovery database changed before identity binding",
        ));
    }
    let identity = fsqlite_vfs::FileIdentity::from_file(&retained)?
        .ok_or_else(|| BeadsError::internal("recovery database identity is unavailable"))?;
    if let Some(stage) = live_stage.as_deref_mut() {
        *stage = "live-recovery".to_string();
    }
    crate::franken_sync::wal_index::with_recovery_exclusion(db_path, identity, || -> Result<()> {
        if let Some(stage) = live_stage {
            *stage = "live-index-install".to_string();
        }
        authority.verify_database_authority()?;
        // The WAL (frames included) must still be the bytes the private
        // recovery rebuilt this index from; any change refuses here.
        if !family_matches_outside_namespace_coordination(
            expected,
            &recovery_family_witness(db_path)?,
        ) {
            return Err(BeadsError::internal(
                "database family changed before recovered-index installation; live family untouched",
            ));
        }
        verify_retained_component(retained_index, index)?;
        if let Some((retained_wal, wal_witness)) = bound_wal.as_ref() {
            verify_retained_component(retained_wal, wal_witness)?;
        }
        if let Some((retained_wal, wal_witness)) = bound_wal.as_ref() {
            // Bind the frame-free WAL first. A process death before the SHM
            // rename then leaves a normal header-only WAL beside a missing or
            // stale regenerable index, which existing startup recovery already
            // recognizes. The opposite order could strand a zero-byte WAL
            // beside a freshly valid SHM without a reason to re-enter recovery.
            let expected_empty = component_for_suffix(expected, "-wal")?;
            bind_live_wal_header(db_path, retained_wal, wal_witness, expected_empty)?;
            if let Err(error) = install_retained_index(db_path, retained_index, index) {
                // The recovered index rename precedes its final parent-directory
                // fsync. If only that durability barrier failed, rolling the WAL
                // back to zero would recreate the incompatible state #561 fixes.
                // Keep a live index only when it still matches the rehearsed
                // witness byte-for-byte; otherwise restore the original WAL.
                if verify_retained_component(&family_component_path(db_path, "-shm"), index).is_ok()
                {
                    return Err(BeadsError::WithContext {
                        context: "WAL-index publication reached a coherent header+index generation, but its final directory durability barrier failed; retained the coherent generation"
                            .to_string(),
                        source: Box::new(error),
                    });
                }
                return match rollback_bound_live_wal(db_path, wal_witness, expected_empty) {
                    Ok(()) => Err(BeadsError::WithContext {
                        context: "WAL-index publication failed before the recovered index became live; restored the original zero-byte WAL"
                            .to_string(),
                        source: Box::new(error),
                    }),
                    Err(rollback_error) => Err(BeadsError::internal(format!(
                        "WAL-index publication failed after generation binding ({error}) and \
                         restoring the original zero-byte WAL also failed ({rollback_error}); \
                         live WAL disposition is indeterminate"
                    ))),
                };
            }
        } else {
            install_retained_index(db_path, retained_index, index)?;
        }
        authority.verify_database_authority()?;
        let after = recovery_family_witness(db_path)?;
        for component in &expected.components {
            if component.suffix == "-shm" || is_namespace_coordination_suffix(&component.suffix) {
                continue;
            }
            let required = if component.suffix == "-wal" {
                bound_wal
                    .as_ref()
                    .map_or(component, |(_, witness)| *witness)
            } else {
                component
            };
            if component_for_suffix(&after, &component.suffix)? != required {
                return Err(BeadsError::internal(format!(
                    "recovery publication changed protected component {:?} outside its verified witness",
                    component.suffix
                )));
            }
        }
        verify_retained_component(&family_component_path(db_path, "-shm"), index)?;
        if let Some((_, wal_witness)) = bound_wal.as_ref() {
            verify_retained_component(&family_component_path(db_path, "-wal"), wal_witness)?;
        }
        Ok(())
    })?
}

fn recover_engine_admission(
    migration: &MigrationContext,
    strict_wal: bool,
    policy: PreexistingIndexCorruption,
) -> Result<EngineRecoveryReceipt> {
    migration.write_authority.verify_database_authority()?;
    refuse_non_regular_component(&migration.db_path)?;
    let raw_before = recovery_family_witness(&migration.db_path)?;
    let (receipt, run_dir) = if index_only_recovery_applies(&migration.db_path, &raw_before)? {
        match recover_index_only(migration, &raw_before)? {
            Some(completed) => completed,
            None => recover_engine_admission_with_complete_backup(migration, strict_wal, policy)?,
        }
    } else {
        recover_engine_admission_with_complete_backup(migration, strict_wal, policy)?
    };
    // Only a completed recovery prunes: a failed or interrupted one must not
    // lose older evidence on its way out.
    match prune_recovery_runs(
        &migration.beads_dir,
        &migration.db_path,
        &run_dir,
        Utc::now(),
    ) {
        Ok(pruned) if !pruned.is_empty() => tracing::info!(
            pruned = pruned.len(),
            kept_recent = RECOVERY_RUNS_KEPT,
            "pruned completed WAL-index recovery runs past the retention window"
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(
            %error,
            "could not prune old WAL-index recovery runs; they are kept"
        ),
    }
    // The same rule for the `.br-wal-index-*` directories each quarantine of
    // a poisoned index leaves beside the database.
    match recovery_failure_receipts(&migration.beads_dir).and_then(|failures| {
        crate::franken_sync::wal_index::prune_quarantined_indexes(
            &migration.db_path,
            RECOVERY_RUNS_KEPT,
            std::time::Duration::from_secs(
                u64::try_from(RECOVERY_RUN_MIN_AGE_DAYS).unwrap_or(7) * 24 * 60 * 60,
            ),
            std::time::SystemTime::now(),
            &failures,
        )
        .map_err(BeadsError::Io)
    }) {
        Ok(pruned) if !pruned.is_empty() => tracing::info!(
            pruned = pruned.len(),
            kept_recent = RECOVERY_RUNS_KEPT,
            "pruned completed WAL-index quarantines past the retention window"
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(
            %error,
            "could not prune old WAL-index quarantines; they are kept"
        ),
    }
    Ok(receipt)
}

/// The text of every `recovery-failed.json` under the recovery runs root. A
/// failed quarantine's error names the directory it retained, which keeps
/// that directory out of [`prune_quarantined_indexes`]'s reach.
///
/// [`prune_quarantined_indexes`]: crate::franken_sync::wal_index::prune_quarantined_indexes
fn recovery_failure_receipts(beads_dir: &Path) -> Result<Vec<String>> {
    let root = migration_runs_root(beads_dir);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(BeadsError::Io(error)),
    };
    let mut receipts = Vec::new();
    for entry in entries {
        let entry = entry.map_err(BeadsError::Io)?;
        match fs::read(entry.path().join("recovery-failed.json")) {
            Ok(bytes) => receipts.push(String::from_utf8_lossy(&bytes).into_owned()),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(error) => return Err(BeadsError::Io(error)),
        }
    }
    Ok(receipts)
}

/// How many of a database's newest WAL-index recovery runs are always kept.
const RECOVERY_RUNS_KEPT: usize = 5;
/// Completed recovery runs younger than this are always kept.
const RECOVERY_RUN_MIN_AGE_DAYS: i64 = 7;
/// Backup scope of a recovery run that copied the whole database family.
const RECOVERY_BACKUP_COMPLETE_FAMILY: &str = "complete-family";
/// Backup scope of a recovery run that only had to rebuild the WAL index.
const RECOVERY_BACKUP_WAL_INDEX_ONLY: &str = "wal-index-only";
/// Marker for an index-only run that handed over to the complete-backup
/// rehearsal: its only copy is the index it reinstated first.
const RECOVERY_SUPERSEDED_RECEIPT: &str = "recovery-superseded.json";
/// Prefix a run directory is renamed to before it is removed, so a removal
/// that stops halfway never leaves something that looks like a live run.
const PRUNING_PREFIX: &str = ".pruning-";

/// Whether recovery only has to rebuild the WAL index: the index has the
/// malformed zero-page shape (#507), the WAL is its bare 32-byte header, and
/// there is no rollback
/// journal. The main database file is then the entire committed state, and
/// rebuilding the index cannot change it, so copying the whole family (twice:
/// backup and private rehearsal) on every such recovery bought nothing but
/// disk use. Stock's checksum-valid empty index no longer enters recovery
/// at all: the pinned engine binds it on the first write (GH #555).
fn index_only_recovery_applies(db_path: &Path, raw_before: &RawFamilyWitness) -> Result<bool> {
    let wal = component_for_suffix(raw_before, "-wal")?;
    let shm = component_for_suffix(raw_before, "-shm")?;
    let journal = component_for_suffix(raw_before, "-journal")?;
    if !(wal.present && wal.length == Some(WAL_HEADER_BYTES) && shm.present && !journal.present) {
        return Ok(false);
    }
    Ok(crate::franken_sync::wal_index::poisoned_index_present(
        db_path,
    )?)
}

/// Rebuild a #507 zero-page index in place, keeping only that index as the
/// pre-state. Main database, WAL and journal must come out byte-identical,
/// which is checked, and the result must pass a full integrity check.
///
/// Returns the completed receipt and its run directory. Returns `None` when
/// the integrity check fails: the database had damage before this recovery,
/// so the original index is reinstated, byte for byte, and the caller runs
/// the complete-backup rehearsal, which classifies and reports it exactly as
/// before.
#[allow(clippy::too_many_lines)]
fn recover_index_only(
    migration: &MigrationContext,
    raw_before: &RawFamilyWitness,
) -> Result<Option<(EngineRecoveryReceipt, PathBuf)>> {
    let db_path = &migration.db_path;
    let shm_witness = component_for_suffix(raw_before, "-shm")?.clone();
    let run_id = allocate_run_id(&migration.beads_dir)?;
    let run_dir = migration_runs_root(&migration.beads_dir).join(run_id);
    let before_dir = run_dir.join("recovery-before");
    ensure_new_directory(&before_dir)?;
    let index_backup = backup_component_path(&before_dir, db_path, "-shm")?;
    copy_regular_file_new(&family_component_path(db_path, "-shm"), &index_backup, None)?;
    sync_directory(&before_dir)?;
    verify_retained_component(&index_backup, &shm_witness)?;
    let mut receipt = EngineRecoveryReceipt {
        schema_version: "br.doctor.schema_migration.recovery.v1",
        database_path: db_path.display().to_string(),
        backup_path: before_dir.display().to_string(),
        backup_scope: RECOVERY_BACKUP_WAL_INDEX_ONLY,
        stage: "live-preflight".to_string(),
        raw_before: raw_before.clone(),
        raw_after: None,
        logical_after: None,
        index_corruption: None,
        error: None,
        failure_kind: None,
    };
    write_json_new(&run_dir.join("recovery-prepared.json"), &receipt)?;
    let operation = (|| -> Result<bool> {
        migration.write_authority.verify_database_authority()?;
        if recovery_family_witness(db_path)? != receipt.raw_before {
            return Err(BeadsError::internal(
                "database family changed before WAL index recovery",
            ));
        }
        recover_existing_family(
            db_path,
            Some(&migration.write_authority),
            Some(&mut receipt.stage),
        )?;
        migration.write_authority.verify_database_authority()?;
        let raw_after = recovery_family_witness(db_path)?;
        require_private_recovery_payload_compatible(
            &migration.db_path,
            &receipt.raw_before,
            &raw_after,
        )?;
        receipt.raw_after = Some(raw_after);
        let logical_after = logical_witness(db_path)?;
        let clean = integrity_check_is_clean(&logical_after.integrity_check);
        receipt.logical_after = Some(logical_after);
        if clean {
            receipt.stage = "complete".to_string();
            return Ok(true);
        }
        receipt.stage = "reinstate-index".to_string();
        let installed = receipt
            .raw_after
            .as_ref()
            .ok_or_else(|| BeadsError::internal("recovery omitted the installed index witness"))?;
        install_recovery_index(
            db_path,
            &index_backup,
            &shm_witness,
            None,
            installed,
            &migration.write_authority,
            None,
        )?;
        migration.write_authority.verify_database_authority()?;
        let reinstated = recovery_family_witness(db_path)?;
        for suffix in ["", "-wal", "-shm", "-journal"] {
            if component_for_suffix(&reinstated, suffix)?
                != component_for_suffix(&receipt.raw_before, suffix)?
            {
                return Err(BeadsError::internal(format!(
                    "reinstating the original WAL index left component {suffix:?} different \
                     from the pre-recovery state"
                )));
            }
        }
        receipt.stage = "superseded".to_string();
        Ok(false)
    })();
    match operation {
        Ok(true) => {
            write_json_new(&run_dir.join("recovery-complete.json"), &receipt)?;
            Ok(Some((receipt, run_dir)))
        }
        Ok(false) => {
            write_json_new(&run_dir.join(RECOVERY_SUPERSEDED_RECEIPT), &receipt)?;
            Ok(None)
        }
        Err(error) => {
            let failure_kind = RecoveryFailureKind::for_error(&receipt.stage, &error);
            receipt.failure_kind = Some(failure_kind);
            receipt.error = Some(error.to_string());
            write_json_new(&run_dir.join("recovery-failed.json"), &receipt)?;
            Err(BeadsError::WithContext {
                context: format!(
                    "WAL index recovery failed at {}; the original index is retained at {}{}",
                    receipt.stage,
                    before_dir.display(),
                    failure_kind.retry_hint()
                ),
                source: Box::new(error),
            })
        }
    }
}

fn bind_live_wal_header(
    db_path: &Path,
    retained_wal: &Path,
    witness: &RawComponentWitness,
    expected_empty: &RawComponentWitness,
) -> Result<()> {
    if !(expected_empty.present && expected_empty.length == Some(0)) {
        return Err(BeadsError::internal(
            "generation binding requires an existing zero-byte live WAL",
        ));
    }
    let header = validate_bound_wal_header(db_path, retained_wal)?;
    let live = family_component_path(db_path, "-wal");
    let metadata = secure_file_metadata(&live)?
        .ok_or_else(|| BeadsError::internal("live zero-byte WAL disappeared before binding"))?;
    if metadata.len() != 0 {
        return Err(BeadsError::internal(
            "live WAL changed before verified generation binding",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(BeadsError::internal(
                "WAL generation binding refuses a hard-linked live WAL",
            ));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut live_file = options.open(&live)?;
    if !same_file_identity(&metadata, &live_file.metadata()?) || live_file.metadata()?.len() != 0 {
        return Err(BeadsError::internal(
            "live WAL identity or length changed before generation binding",
        ));
    }
    // Until the header has been written, synced, and read back through this
    // retained descriptor, every failure is rolled back to the exact original
    // zero-byte WAL. This is the only protected-payload mutation in #561's
    // recovery exception. A failed rollback is reported as indeterminate
    // rather than pretending the recovery preserved its pre-state.
    let binding = (|| -> std::io::Result<()> {
        live_file.write_all(&header)?;
        live_file.sync_all()?;
        if live_file.metadata()?.len() != WAL_HEADER_BYTES {
            return Err(std::io::Error::other(
                "generation-bound WAL has an unexpected length after sync",
            ));
        }
        live_file.rewind()?;
        let mut observed = [0_u8; 32];
        live_file.read_exact(&mut observed)?;
        if observed != header {
            return Err(std::io::Error::other(
                "generation-bound WAL read-back differs from the rehearsed header",
            ));
        }
        Ok(())
    })();
    if let Err(error) = binding {
        let rollback = (|| -> std::io::Result<()> {
            live_file.set_len(0)?;
            live_file.sync_all()?;
            if live_file.metadata()?.len() != 0 {
                return Err(std::io::Error::other(
                    "generation-binding rollback did not restore a zero-byte WAL",
                ));
            }
            Ok(())
        })();
        return match rollback {
            Ok(()) => Err(BeadsError::WithContext {
                context:
                    "WAL generation binding failed before commit; restored the original zero-byte WAL"
                        .to_string(),
                source: Box::new(BeadsError::Io(error)),
            }),
            Err(rollback_error) => Err(BeadsError::internal(format!(
                "WAL generation binding failed ({error}) and restoring the original zero-byte WAL \
                 also failed ({rollback_error}); live WAL disposition is indeterminate"
            ))),
        };
    }

    // No fallible filesystem operation follows the commit point. The exact
    // bytes were validated before the write and read back after the durable
    // sync while namespace/main-file exclusion is still held by the caller.
    drop(live_file);
    let _ = witness;
    Ok(())
}

fn rollback_bound_live_wal(
    db_path: &Path,
    bound: &RawComponentWitness,
    expected_empty: &RawComponentWitness,
) -> Result<()> {
    if !(expected_empty.present && expected_empty.length == Some(0)) {
        return Err(BeadsError::internal(
            "generation-binding rollback requires an originally present zero-byte WAL",
        ));
    }
    let live = family_component_path(db_path, "-wal");
    let metadata = secure_file_metadata(&live)?
        .ok_or_else(|| BeadsError::internal("generation-bound WAL disappeared before rollback"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(BeadsError::internal(
                "generation-binding rollback refuses a hard-linked live WAL",
            ));
        }
    }
    verify_component_bytes(&live, &metadata, bound)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(&live)?;
    if !same_file_identity(&metadata, &file.metadata()?)
        || file.metadata()?.len() != WAL_HEADER_BYTES
    {
        return Err(BeadsError::internal(
            "generation-bound WAL changed identity or length before rollback",
        ));
    }
    file.set_len(0)?;
    file.sync_all()?;
    if file.metadata()?.len() != 0 {
        return Err(BeadsError::internal(
            "generation-binding rollback did not restore a zero-byte WAL",
        ));
    }
    Ok(())
}

/// Check a retained copy against the witness it was taken under.
fn verify_retained_component(copy: &Path, witness: &RawComponentWitness) -> Result<()> {
    let metadata = secure_file_metadata(copy)?.ok_or_else(|| {
        BeadsError::internal(format!("retained copy is missing: {}", copy.display()))
    })?;
    let (length, sha256) = hash_regular_file(copy, &metadata)?;
    if witness.length != Some(length) || witness.sha256.as_deref() != Some(sha256.as_str()) {
        return Err(BeadsError::internal(format!(
            "retained copy does not match the pre-recovery witness: {}",
            copy.display()
        )));
    }
    Ok(())
}

/// Copy an already-verified index to the live -shm name atomically, preserving
/// permissions. Called only while recovery exclusion and family authority hold.
fn install_retained_index(
    db_path: &Path,
    retained: &Path,
    witness: &RawComponentWitness,
) -> Result<()> {
    let live = family_component_path(db_path, "-shm");
    let parent = live
        .parent()
        .ok_or_else(|| BeadsError::internal("WAL index path has no parent directory"))?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let staged = parent.join(format!(
        ".{}.reinstate-{}-{nonce}.tmp",
        live.file_name()
            .map_or_else(|| "shm".into(), |name| name.to_string_lossy()),
        std::process::id()
    ));
    copy_regular_file_new(retained, &staged, witness.unix_mode)?;
    let installed = verify_retained_component(&staged, witness)
        .and_then(|()| fs::rename(&staged, &live).map_err(BeadsError::Io));
    if installed.is_err() {
        // Our own staging copy; the retained original is untouched.
        let _ = fs::remove_file(&staged);
    }
    installed?;
    sync_directory(parent)
}

/// Remove this database's completed WAL-index recovery runs that are both
/// outside the newest [`RECOVERY_RUNS_KEPT`] and older than
/// [`RECOVERY_RUN_MIN_AGE_DAYS`].
///
/// Deliberately narrow. Only directories br created under
/// `.br_recovery/schema-migrations/` with a recovery receipt for this
/// database count as recovery runs. A run is removed only when it finished
/// with agreeing, recognized preparation/completion receipts and the intact
/// backup, and carries no failure receipt. A superseded index-only run is kept:
/// its marker predates the follow-on complete backup and names no successor.
/// Failed, partial, foreign, and unrecognized evidence is never removed, and
/// neither is `current_run`. Schema-migration runs (`undo` reads their backups)
/// have no recovery receipt and are never touched. A staged `.pruning-` name
/// alone grants no deletion authority.
#[allow(clippy::too_many_lines)]
fn prune_recovery_runs(
    beads_dir: &Path,
    db_path: &Path,
    current_run: &Path,
    now: chrono::DateTime<Utc>,
) -> Result<Vec<PathBuf>> {
    // No-replace staging and descriptor identity are prerequisites, including
    // for resumed removals. Never fall back to an overwriting rename.
    if !cfg!(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        windows
    )) {
        return Ok(Vec::new());
    }
    let root = migration_runs_root(beads_dir);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(BeadsError::Io(error)),
    };
    let Some(root_directory) = open_recovery_pruning_entry(&root, true)? else {
        return Ok(Vec::new());
    };
    let database_path = db_path.display().to_string();
    let min_age = chrono::Duration::days(RECOVERY_RUN_MIN_AGE_DAYS);
    let mut runs = Vec::new();
    let mut staged_runs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(BeadsError::Io)?;
        let file_type = entry.file_type().map_err(BeadsError::Io)?;
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if let Some(original_name) = name.strip_prefix(PRUNING_PREFIX) {
            let Some(created) = recovery_run_timestamp(original_name) else {
                continue;
            };
            let original = root.join(original_name);
            if original == current_run || path == current_run || now - created < min_age {
                continue;
            }
            staged_runs.push((created, path, original));
            continue;
        }
        let Some(created) = recovery_run_timestamp(&name) else {
            continue;
        };
        // Count owned runs from their preparation only. Newest, current and
        // young evidence is retained regardless of its verdict, so scanning
        // it must not rehash every backup accumulated by a busy agent fleet.
        let Some(prepared) = read_recovery_pruning_receipt(&path.join("recovery-prepared.json"))?
        else {
            continue;
        };
        if prepared.database_path != database_path {
            continue;
        }
        runs.push((created, path));
    }
    // Newest first; ties broken by name so the order is total.
    runs.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
    for (created, path, original) in staged_runs {
        // Staging is not proof that the retention window still permits
        // deletion. Require five newer, owned, unstaged runs; aliases never
        // count twice, and keeping additional staged evidence is conservative.
        if !runs
            .get(RECOVERY_RUNS_KEPT - 1)
            .is_some_and(|(kept_created, kept_path)| {
                (kept_created, kept_path) > (&created, &original)
            })
        {
            continue;
        }
        let Some(directory) = open_recovery_pruning_entry(&path, true)? else {
            continue;
        };
        // A partial removal that lost its proof remains retained. The
        // receipts still name the original run, not its staging alias.
        if !recovery_pruning_entry_unchanged(&root, &root_directory, true)? {
            return Ok(Vec::new());
        }
        if let Err(error) = remove_verified_recovery_run(&path, &original, db_path, &directory) {
            tracing::warn!(run = %path.display(), %error, "could not remove verified staged recovery run");
        }
    }
    let mut pruned = Vec::new();
    for (created, path) in runs.into_iter().skip(RECOVERY_RUNS_KEPT) {
        if path == current_run || now - created < min_age {
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        let mut doomed_name = OsString::from(PRUNING_PREFIX);
        doomed_name.push(name);
        let doomed = root.join(doomed_name);
        // Discovery selects candidates, not deletion authority. Keep only this
        // candidate's descriptor while checking and removing it; thousands of
        // retained runs must not consume thousands of open descriptors.
        let Some(directory) = open_recovery_pruning_entry(&path, true)? else {
            continue;
        };
        if !recovery_pruning_entry_unchanged(&root, &root_directory, true)?
            || recovery_run_status(&path, &path, db_path)? != Some(RecoveryRunStatus::Finished)
            || !recovery_pruning_entry_unchanged(&path, &directory, true)?
        {
            continue;
        }
        if let Err(error) = rename_path_no_replace(&path, &doomed) {
            tracing::warn!(run = %path.display(), %error, "could not set aside old recovery run");
            continue;
        }
        match remove_verified_recovery_run(&doomed, &path, db_path, &directory) {
            Ok(true) => pruned.push(path),
            Ok(false) => {
                tracing::warn!(run = %doomed.display(), "recovery evidence changed; staged run is retained");
            }
            Err(error) => {
                tracing::warn!(run = %doomed.display(), %error, "could not remove old recovery run");
            }
        }
    }
    Ok(pruned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoveryRunStatus {
    Finished,
    /// Failed, or prepared without a verdict (interrupted, or running).
    Retained,
}

/// The creation time `allocate_run_id` encodes at the front of a run name
/// (`20260930T120000.123456Z-<pid>-<n>`).
fn recovery_run_timestamp(name: &str) -> Option<chrono::DateTime<Utc>> {
    let (stamp, _) = name.split_once("Z-")?;
    chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%S%.f")
        .ok()
        .map(|naive| naive.and_utc())
}

/// Classify a run directory as a recovery run of `db_path`, or `None`
/// for anything else (schema-migration runs, other databases' runs, runs
/// whose receipt this binary cannot read). Never follow receipt-supplied paths:
/// `recorded_dir` is the original sibling name before no-replace staging.
fn recovery_run_status(
    run_dir: &Path,
    recorded_dir: &Path,
    db_path: &Path,
) -> Result<Option<RecoveryRunStatus>> {
    let Some(prepared) = read_recovery_pruning_receipt(&run_dir.join("recovery-prepared.json"))?
    else {
        return Ok(None);
    };
    if prepared.database_path != db_path.display().to_string() {
        return Ok(None);
    }
    let retained = Some(RecoveryRunStatus::Retained);
    // Any failure entry is a veto, including a malformed file or a symlink.
    match fs::symlink_metadata(run_dir.join("recovery-failed.json")) {
        Ok(_) => return Ok(retained),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(BeadsError::Io(error)),
    }
    let Some(completed) = read_recovery_pruning_receipt(&run_dir.join("recovery-complete.json"))?
    else {
        return Ok(retained);
    };
    if !recovery_pruning_receipts_agree(&prepared, &completed, recorded_dir) {
        return Ok(retained);
    }
    let index_only = prepared.backup_scope == RECOVERY_BACKUP_WAL_INDEX_ONLY;
    let directories: &[&str] = if index_only {
        &["recovery-before"]
    } else {
        &["recovery-before", "recovery-probe"]
    };
    if !recovery_pruning_directory_contents(
        run_dir,
        &[
            OsString::from("recovery-prepared.json"),
            OsString::from("recovery-complete.json"),
        ],
        directories,
    )? || !recovery_pruning_backup_matches(
        &run_dir.join("recovery-before"),
        db_path,
        &prepared.raw_before,
        index_only,
    )? {
        return Ok(retained);
    }
    if !index_only
        && !recovery_pruning_probe_matches(
            &run_dir.join("recovery-probe"),
            recorded_dir,
            db_path,
            &prepared.raw_before,
        )?
    {
        return Ok(retained);
    }
    Ok(Some(RecoveryRunStatus::Finished))
}

/// Only fields emitted by the known recovery writer can authorize pruning.
/// Nullable witness fields are required: absence is not the emitted null.
/// The pruning-only nested readers reject unknown and duplicate proof fields
/// without tightening unrelated migration receipt deserialization.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryPruningReceipt {
    schema_version: String,
    database_path: String,
    backup_path: String,
    backup_scope: String,
    stage: String,
    #[serde(deserialize_with = "deserialize_recovery_pruning_raw")]
    raw_before: RawFamilyWitness,
    #[serde(deserialize_with = "deserialize_optional_recovery_pruning_raw")]
    raw_after: Option<RawFamilyWitness>,
    #[serde(deserialize_with = "deserialize_optional_recovery_pruning_logical")]
    logical_after: Option<LogicalDatabaseWitness>,
    error: serde_json::Value,
    #[serde(default, deserialize_with = "present_recovery_pruning_field")]
    index_corruption: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "present_recovery_pruning_field")]
    failure_kind: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryPruningRaw {
    components: Vec<RecoveryPruningComponent>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryPruningComponent {
    suffix: String,
    present: bool,
    #[serde(deserialize_with = "required_recovery_pruning_option")]
    length: Option<u64>,
    #[serde(deserialize_with = "required_recovery_pruning_option")]
    sha256: Option<String>,
    #[serde(deserialize_with = "required_recovery_pruning_option")]
    unix_mode: Option<u32>,
}

impl From<RecoveryPruningRaw> for RawFamilyWitness {
    fn from(raw: RecoveryPruningRaw) -> Self {
        Self {
            components: raw
                .components
                .into_iter()
                .map(|component| RawComponentWitness {
                    suffix: component.suffix,
                    present: component.present,
                    length: component.length,
                    sha256: component.sha256,
                    unix_mode: component.unix_mode,
                })
                .collect(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryPruningLogical {
    user_version: u32,
    integrity_check: String,
    schema_sha256: String,
    contents_sha256: String,
    tables: Vec<RecoveryPruningTable>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryPruningTable {
    name: String,
    row_count: u64,
    rows_sha256: String,
}

impl From<RecoveryPruningLogical> for LogicalDatabaseWitness {
    fn from(logical: RecoveryPruningLogical) -> Self {
        Self {
            user_version: logical.user_version,
            integrity_check: logical.integrity_check,
            schema_sha256: logical.schema_sha256,
            contents_sha256: logical.contents_sha256,
            tables: logical
                .tables
                .into_iter()
                .map(|table| LogicalTableWitness {
                    name: table.name,
                    row_count: table.row_count,
                    rows_sha256: table.rows_sha256,
                })
                .collect(),
        }
    }
}

fn required_recovery_pruning_option<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

fn deserialize_recovery_pruning_raw<'de, D>(
    deserializer: D,
) -> std::result::Result<RawFamilyWitness, D::Error>
where
    D: serde::Deserializer<'de>,
{
    RecoveryPruningRaw::deserialize(deserializer).map(Into::into)
}

fn deserialize_optional_recovery_pruning_raw<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<RawFamilyWitness>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<RecoveryPruningRaw>::deserialize(deserializer).map(|raw| raw.map(Into::into))
}

fn deserialize_optional_recovery_pruning_logical<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<LogicalDatabaseWitness>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<RecoveryPruningLogical>::deserialize(deserializer)
        .map(|logical| logical.map(Into::into))
}

fn present_recovery_pruning_field<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

fn recovery_pruning_receipts_agree(
    prepared: &RecoveryPruningReceipt,
    completed: &RecoveryPruningReceipt,
    recorded_dir: &Path,
) -> bool {
    let index_only = prepared.backup_scope == RECOVERY_BACKUP_WAL_INDEX_ONLY;
    let expected_preparation = if index_only {
        // 0.7.4 used live-recovery before performing the live preflight.
        matches!(prepared.stage.as_str(), "live-preflight" | "live-recovery")
    } else {
        prepared.backup_scope == RECOVERY_BACKUP_COMPLETE_FAMILY
            && prepared.stage == "private-recovery"
    };
    if !expected_preparation
        || prepared.schema_version != "br.doctor.schema_migration.recovery.v1"
        || completed.schema_version != prepared.schema_version
        || completed.database_path != prepared.database_path
        || prepared.backup_path != recorded_dir.join("recovery-before").display().to_string()
        || completed.backup_path != prepared.backup_path
        || completed.backup_scope != prepared.backup_scope
        || completed.raw_before != prepared.raw_before
        || completed.stage != "complete"
        || prepared.raw_after.is_some()
        || prepared.logical_after.is_some()
        || !prepared.error.is_null()
        || !completed.error.is_null()
        || prepared.failure_kind.is_some()
        || completed.failure_kind.is_some()
        || prepared.index_corruption.is_some()
        || completed.index_corruption.is_some()
        || !recovery_pruning_raw_is_valid(&prepared.raw_before)
    {
        return false;
    }
    let Some(after) = &completed.raw_after else {
        return false;
    };
    let Some(logical) = &completed.logical_after else {
        return false;
    };
    if !recovery_pruning_raw_is_valid(after)
        || !integrity_check_is_clean(&logical.integrity_check)
        || !recovery_pruning_hash_is_valid(&logical.schema_sha256)
        || !recovery_pruning_hash_is_valid(&logical.contents_sha256)
        || logical
            .tables
            .iter()
            .any(|table| !recovery_pruning_hash_is_valid(&table.rows_sha256))
        || require_recovery_payload_unchanged(&prepared.raw_before, after).is_err()
        || !prepared
            .raw_before
            .components
            .iter()
            .map(|component| &component.suffix)
            .eq(after.components.iter().map(|component| &component.suffix))
    {
        return false;
    }
    !index_only
        || (component_for_suffix(&prepared.raw_before, "-wal")
            .is_ok_and(|wal| wal.present && wal.length == Some(WAL_HEADER_BYTES))
            && component_for_suffix(&prepared.raw_before, "-shm").is_ok_and(|shm| shm.present)
            && component_for_suffix(&prepared.raw_before, "-journal")
                .is_ok_and(|journal| !journal.present))
}

fn recovery_pruning_hash_is_valid(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn recovery_pruning_raw_is_valid(witness: &RawFamilyWitness) -> bool {
    let known: Vec<&str> = std::iter::once("")
        .chain(config::db_sidecar_suffixes().copied())
        .collect();
    let mut seen = std::collections::HashSet::new();
    witness.components.len() >= FAMILY_SUFFIXES.len()
        && witness.components.iter().all(|component| {
            known.contains(&component.suffix.as_str())
                && seen.insert(component.suffix.as_str())
                && if component.present {
                    component.length.is_some()
                        && component
                            .sha256
                            .as_deref()
                            .is_some_and(recovery_pruning_hash_is_valid)
                } else {
                    component.length.is_none()
                        && component.sha256.is_none()
                        && component.unix_mode.is_none()
                }
        })
        && FAMILY_SUFFIXES.iter().all(|suffix| seen.contains(suffix))
        && component_for_suffix(witness, "").is_ok_and(|main| main.present)
}

fn recovery_pruning_identity(file: &File) -> Result<fsqlite_vfs::FileIdentity> {
    fsqlite_vfs::FileIdentity::from_file(file)?
        .ok_or_else(|| BeadsError::internal("recovery pruning cannot verify filesystem identity"))
}

/// Open without following aliases or waiting on special files. A retained
/// descriptor prevents an unlinked directory's file ID from being reused.
fn open_recovery_pruning_entry(path: &Path, directory: bool) -> Result<Option<File>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if if directory {
        !metadata.is_dir()
    } else {
        !metadata.is_file()
    } {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Even an eventual rejection must not open a known alias of a live
        // SQLite inode: closing it can release this process's POSIX locks.
        if !directory && metadata.nlink() != 1 {
            return Ok(None);
        }
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            libc::O_NOFOLLOW
                | libc::O_CLOEXEC
                | if directory {
                    libc::O_DIRECTORY
                } else {
                    libc::O_NONBLOCK
                },
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        options.custom_flags(
            FILE_FLAG_OPEN_REPARSE_POINT
                | if directory {
                    FILE_FLAG_BACKUP_SEMANTICS
                } else {
                    0
                },
        );
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    if if directory {
        !opened.is_dir()
    } else {
        !opened.is_file()
    } {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !directory && opened.nlink() != 1 {
            return Ok(None);
        }
    }
    let _ = recovery_pruning_identity(&file)?;
    Ok(Some(file))
}

fn recovery_pruning_entry_unchanged(path: &Path, retained: &File, directory: bool) -> Result<bool> {
    let Some(current) = open_recovery_pruning_entry(path, directory)? else {
        return Ok(false);
    };
    Ok(recovery_pruning_identity(&current)? == recovery_pruning_identity(retained)?)
}

fn read_recovery_pruning_receipt(path: &Path) -> Result<Option<RecoveryPruningReceipt>> {
    const LIMIT: u64 = 16 * 1024 * 1024;
    let Some(mut file) = open_recovery_pruning_entry(path, false)? else {
        return Ok(None);
    };
    if file.metadata()?.len() > LIMIT {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    (&mut file).take(LIMIT + 1).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > LIMIT
        || !recovery_pruning_entry_unchanged(path, &file, false)?
    {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&bytes).ok())
}

fn recovery_pruning_directory_contents(
    dir: &Path,
    files: &[OsString],
    directories: &[&str],
) -> Result<bool> {
    let Some(retained) = open_recovery_pruning_entry(dir, true)? else {
        return Ok(false);
    };
    let mut found = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        if !((kind.is_file() && files.contains(&name))
            || (kind.is_dir() && directories.iter().any(|expected| name == *expected)))
        {
            return Ok(false);
        }
        found += 1;
    }
    Ok(found == files.len() + directories.len()
        && recovery_pruning_entry_unchanged(dir, &retained, true)?)
}

fn recovery_pruning_file_matches(path: &Path, component: &RawComponentWitness) -> Result<bool> {
    let Some(mut file) = open_recovery_pruning_entry(path, false)? else {
        return Ok(false);
    };
    if component.length != Some(file.metadata()?.len()) {
        return Ok(false);
    }
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024].into_boxed_slice();
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(
        component.sha256.as_deref() == Some(hex_digest(digest.finalize().as_slice()).as_str())
            && component.length == Some(file.metadata()?.len())
            && recovery_pruning_entry_unchanged(path, &file, false)?,
    )
}

fn recovery_pruning_backup_matches(
    dir: &Path,
    db_path: &Path,
    before: &RawFamilyWitness,
    index_only: bool,
) -> Result<bool> {
    let mut names = Vec::new();
    for component in &before.components {
        if !component.present || (index_only && component.suffix != "-shm") {
            continue;
        }
        let path = backup_component_path(dir, db_path, &component.suffix)?;
        let Some(name) = path.file_name() else {
            return Ok(false);
        };
        names.push(name.to_os_string());
        if !recovery_pruning_file_matches(&path, component)? {
            return Ok(false);
        }
    }
    recovery_pruning_directory_contents(dir, &names, &[])
}

fn recovery_pruning_probe_matches(
    dir: &Path,
    recorded_run: &Path,
    db_path: &Path,
    before: &RawFamilyWitness,
) -> Result<bool> {
    let mut names = Vec::new();
    for suffix in std::iter::once("").chain(config::db_sidecar_suffixes().copied()) {
        let path = backup_component_path(dir, db_path, suffix)?;
        let Some(file) = open_recovery_pruning_entry(&path, false)? else {
            continue;
        };
        if let Some(name) = path.file_name() {
            names.push(name.to_os_string());
        }
        drop(file);
    }
    let quarantine = match recovery_probe_directories(dir, recorded_run, db_path)? {
        ProbeDirectories::Empty => None,
        ProbeDirectories::FinishedQuarantine(name) => Some(name),
        ProbeDirectories::Unrecognized => return Ok(false),
    };
    let directories: Vec<&str> = quarantine.as_deref().into_iter().collect();
    if !recovery_pruning_directory_contents(dir, &names, &directories)? {
        return Ok(false);
    }
    for suffix in ["", "-wal", "-journal"] {
        let component = component_for_suffix(before, suffix)?;
        let path = backup_component_path(dir, db_path, suffix)?;
        if component.present {
            if !recovery_pruning_file_matches(&path, component)? {
                return Ok(false);
            }
        } else if fs::symlink_metadata(path).is_ok() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The subdirectories of a run's private `recovery-probe/` copy.
enum ProbeDirectories {
    Empty,
    /// The rehearsal opens its probe copy like a live database, so a #507
    /// poisoned index there is quarantined beside it (GH#545).
    FinishedQuarantine(String),
    /// Anything else keeps the run.
    Unrecognized,
}

/// Admit exactly one finished quarantine of the probe database, checked by
/// the same evidence rules that retain or remove live quarantines.
fn recovery_probe_directories(
    dir: &Path,
    recorded_run: &Path,
    db_path: &Path,
) -> Result<ProbeDirectories> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        // The directory check that follows refuses a missing probe.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ProbeDirectories::Empty);
        }
        Err(error) => return Err(BeadsError::Io(error)),
    };
    let mut directories = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            directories.push(entry.file_name());
        }
    }
    let name = match directories.as_slice() {
        [] => return Ok(ProbeDirectories::Empty),
        [name] => match name.to_str() {
            Some(name) => name.to_string(),
            None => return Ok(ProbeDirectories::Unrecognized),
        },
        _ => return Ok(ProbeDirectories::Unrecognized),
    };
    // The quarantine recorded the probe's canonical path at its original run
    // name; a run being pruned may already be renamed aside.
    let (Some(root), Some(run_name)) = (recorded_run.parent(), recorded_run.file_name()) else {
        return Ok(ProbeDirectories::Unrecognized);
    };
    let Ok(root) = fs::canonicalize(root) else {
        return Ok(ProbeDirectories::Unrecognized);
    };
    let recorded_probe = root.join(run_name).join("recovery-probe");
    let probe_db = backup_component_path(dir, db_path, "")?;
    let Some(db_name) = probe_db.file_name() else {
        return Ok(ProbeDirectories::Unrecognized);
    };
    if crate::franken_sync::wal_index::is_finished_quarantine(
        &dir.join(&name),
        &recorded_probe.join(&name),
        &recorded_probe.join(db_name).display().to_string(),
    )? {
        Ok(ProbeDirectories::FinishedQuarantine(name))
    } else {
        Ok(ProbeDirectories::Unrecognized)
    }
}

/// Detect observed replacement and evidence drift before recursive removal.
/// This is not an atomic delete against arbitrary concurrent filesystem writers.
fn remove_verified_recovery_run(
    dir: &Path,
    recorded_dir: &Path,
    db_path: &Path,
    retained: &File,
) -> Result<bool> {
    if !recovery_pruning_entry_unchanged(dir, retained, true)?
        || recovery_run_status(dir, recorded_dir, db_path)? != Some(RecoveryRunStatus::Finished)
        || !recovery_pruning_entry_unchanged(dir, retained, true)?
    {
        return Ok(false);
    }
    let parent = dir
        .parent()
        .ok_or_else(|| BeadsError::internal("recovery run has no parent"))?;
    sync_directory(parent)?;
    fs::remove_dir_all(dir)?;
    Ok(true)
}

fn recover_engine_admission_with_complete_backup(
    migration: &MigrationContext,
    strict_wal: bool,
    policy: PreexistingIndexCorruption,
) -> Result<(EngineRecoveryReceipt, PathBuf)> {
    migration.write_authority.verify_database_authority()?;
    refuse_non_regular_component(&migration.db_path)?;
    let raw_before = recovery_family_witness(&migration.db_path)?;
    let run_id = allocate_run_id(&migration.beads_dir)?;
    let run_dir = migration_runs_root(&migration.beads_dir).join(run_id);
    let before_dir = run_dir.join("recovery-before");
    ensure_new_directory(&before_dir)?;
    copy_family_to_backup(&migration.db_path, &before_dir, &raw_before)?;
    verify_backup_family(&migration.db_path, &before_dir, &raw_before)?;
    let mut receipt = EngineRecoveryReceipt {
        schema_version: "br.doctor.schema_migration.recovery.v1",
        database_path: migration.db_path.display().to_string(),
        backup_path: before_dir.display().to_string(),
        backup_scope: RECOVERY_BACKUP_COMPLETE_FAMILY,
        stage: "private-recovery".to_string(),
        raw_before,
        raw_after: None,
        logical_after: None,
        index_corruption: None,
        error: None,
        failure_kind: None,
    };
    write_json_new(&run_dir.join("recovery-prepared.json"), &receipt)?;
    let operation = (|| -> Result<()> {
        let probe_dir = run_dir.join("recovery-probe");
        ensure_new_directory(&probe_dir)?;
        let backup_db = backup_component_path(&before_dir, &migration.db_path, "")?;
        copy_family_to_backup(&backup_db, &probe_dir, &receipt.raw_before)?;
        verify_backup_family(&backup_db, &probe_dir, &receipt.raw_before)?;
        let probe_db = backup_component_path(&probe_dir, &migration.db_path, "")?;
        let probe_before = recovery_family_witness(&probe_db)?;
        if strict_wal {
            crate::storage::sqlite::validate_wal_for_index_recovery(&probe_db)?;
        }
        recover_existing_family(&probe_db, None, None)?;
        let probe_after = recovery_family_witness(&probe_db)?;
        require_private_recovery_payload_compatible(&probe_db, &probe_before, &probe_after)?;
        let expected = logical_witness(&probe_db)?;
        if !integrity_check_is_clean(&expected.integrity_check) {
            receipt.index_corruption = Some(admit_preexisting_index_damage(
                &probe_db,
                &run_dir.join("index-rehearsal"),
                &expected,
                policy,
            )?);
        }
        receipt.stage = "live-preflight".to_string();
        migration.write_authority.verify_database_authority()?;
        if recovery_family_witness(&migration.db_path)? != receipt.raw_before {
            return Err(BeadsError::internal(
                "database family changed during recovery rehearsal",
            ));
        }
        verify_backup_family(&migration.db_path, &before_dir, &receipt.raw_before)?;
        publish_recovered_index(
            &migration.db_path,
            &probe_db,
            &receipt.raw_before,
            &migration.write_authority,
            Some(&mut receipt.stage),
        )?;
        migration.write_authority.verify_database_authority()?;
        let raw_after = recovery_family_witness(&migration.db_path)?;
        require_private_recovery_payload_compatible(
            &migration.db_path,
            &receipt.raw_before,
            &raw_after,
        )?;
        receipt.raw_after = Some(raw_after);
        receipt.logical_after = Some(logical_witness(&migration.db_path)?);
        if receipt.logical_after.as_ref() != Some(&expected) {
            return Err(BeadsError::internal(
                "live engine recovery differs from the private witness",
            ));
        }
        receipt.stage = "complete".to_string();
        Ok(())
    })();
    if let Err(error) = operation {
        let failure_kind = RecoveryFailureKind::for_error(&receipt.stage, &error);
        receipt.failure_kind = Some(failure_kind);
        receipt.error = Some(error.to_string());
        write_json_new(&run_dir.join("recovery-failed.json"), &receipt)?;
        return Err(BeadsError::WithContext {
            context: format!(
                "engine recovery failed at {}; complete pre-state retained at {}{}",
                receipt.stage,
                before_dir.display(),
                failure_kind.retry_hint()
            ),
            source: Box::new(error),
        });
    }
    write_json_new(&run_dir.join("recovery-complete.json"), &receipt)?;
    Ok((receipt, run_dir))
}

#[allow(clippy::too_many_lines)]
fn build_plan(db_path: &Path) -> Result<MigrationPlanReceipt> {
    refuse_non_regular_component(db_path)?;
    let logical_witness = logical_witness(db_path)?;
    let raw_witness = raw_family_witness(db_path)?;
    let target = current_schema_version()?;
    let from = logical_witness.user_version;
    let database_path = db_path.display().to_string();
    let integrity_clean = integrity_check_is_clean(&logical_witness.integrity_check);

    if from == target {
        let conn = open_read_only(db_path)?;
        let upgrade = reviewed_runtime_schema_upgrade(&conn).and_then(|upgrade| {
            if upgrade.is_some() || !integrity_clean {
                if !integrity_clean
                    && !integrity_check_is_repairable(&logical_witness.integrity_check)
                {
                    return Err(BeadsError::internal(format!(
                        "database declares the current schema version but its integrity diagnostics \
                         are not eligible for reviewed page-layout maintenance: {:?}",
                        logical_witness.integrity_check
                    )));
                }
                // A pending merge binds raw schema SQL and root pages. Even
                // same-version page maintenance changes that authority.
                // A clean current layout can still return a read-only no-op.
                refuse_schema_repair_during_pending_merge(&conn)?;
            }
            Ok((upgrade, query_application_id(&conn)?))
        });
        close_connection(conn)?;
        let (schema19_runtime_upgrade, application_id) = upgrade?;
        if schema19_runtime_upgrade.is_some() || !integrity_clean {
            let mut forecast = MigrationForecast {
                from_version: from,
                to_version: target,
                content_hash_rows_rebuilt: 0,
                gate_result_history_created: false,
                gate_reporter_columns_added: false,
                comment_revisions_added: false,
                prerequisites_column_added: false,
                dependency_type_key_added: false,
                legacy_v15_conversion: None,
                legacy_v4_conversion: None,
                content_hash_refresh_profile: None,
                schema19_runtime_upgrade,
                schema19_preservation: None,
                application_id: Some(application_id),
                post_migration_maintenance: true,
            };
            if schema19_runtime_upgrade.is_some() {
                let preservation = capture_reviewed_state_preservation(db_path, &forecast)?
                    .ok_or_else(|| {
                        BeadsError::internal("schema19 plan omitted its preservation witness")
                    })?;
                forecast.schema19_preservation = Some(Schema19PreservationProfile {
                    profile: SCHEMA19_PRESERVATION_PROFILE.to_owned(),
                    source_sha256: schema19_preservation_digest(
                        &preservation,
                        SCHEMA19_PRESERVATION_PROFILE,
                    )?,
                });
            }
            let plan_token = compute_plan_token(&database_path, &logical_witness, &forecast)?;
            return Ok(MigrationPlanReceipt {
                schema_version: PLAN_SCHEMA.to_string(),
                eligible: true,
                database_path,
                from_version: from,
                to_version: target,
                raw_witness,
                logical_witness,
                forecast: Some(forecast),
                apply_command: Some(format!(
                    "br doctor migrate-schema apply --plan-token {plan_token}"
                )),
                plan_token: Some(plan_token),
                note: if schema19_runtime_upgrade.is_some() {
                    "the schema-19 layout requires the reviewed v0.7.6 runtime upgrade. Apply \
                     adds only the forecast receipt table and nullable close attribution column, \
                     preserves every existing database record and operator schema. The token \
                     also binds original storage values, application/operator rowids and sequence \
                     reservations, so rowid-only changes require a fresh plan. Apply retains \
                     the complete original SQLite family for guarded undo. user_version stays \
                     19; v0.7.6 cannot read the upgraded close_metadata layout. Replacing only \
                     the executable is not a safe downgrade: use this br's receipt-bound undo \
                     before further writes or restore the complete pre-upgrade database family"
                        .to_string()
                } else {
                    "the current schema has a repairable page-layout diagnostic; apply will \
                     preserve a complete recovery bundle, checkpoint, rebuild indexes, rewrite \
                     the database pages, and require a clean fresh-connection integrity check"
                        .to_string()
                },
            });
        }
        return Ok(MigrationPlanReceipt {
            schema_version: PLAN_SCHEMA.to_string(),
            eligible: false,
            database_path,
            from_version: from,
            to_version: target,
            raw_witness,
            logical_witness,
            forecast: None,
            plan_token: None,
            apply_command: None,
            note: "database already has the current canonical schema; no migration is needed"
                .to_string(),
        });
    }
    if from > target {
        return Err(BeadsError::Config(format!(
            "database schema {from} is newer than supported schema {target}; this executable \
             cannot upgrade or heal it. Replacing only the executable is not a safe rollback; \
             use a supporting release or a verified undo of the complete database family"
        )));
    }
    if !REVIEWED_MIGRATION_SOURCE_VERSIONS.contains(&from) {
        return Err(BeadsError::internal(format!(
            "reviewed schema migration is available only from source schemas 4, 13, 14, 15, 16, 17, 18, 19, and 20 \
             to {target}; observed unsupported source version {from}. The original database \
             remains authoritative: JSONL reconstruction cannot establish lossless preservation. \
             Use `br doctor migrate-schema heal --dry-run` to audit this tracker, then use a \
             release supporting its schema or a reviewed migration for that source version"
        )));
    }
    if !integrity_clean && !integrity_check_is_repairable(&logical_witness.integrity_check) {
        return Err(BeadsError::internal(format!(
            "schema migration refused because PRAGMA integrity_check returned diagnostics that \
             are not eligible for reviewed page-layout maintenance: {:?}",
            logical_witness.integrity_check
        )));
    }

    let conn = open_read_only(db_path)?;
    refuse_schema_repair_during_pending_merge(&conn)?;
    require_source_tables(&conn, from)?;
    let legacy_v15 = attest_reviewed_migration_source_core_tables(&conn)?;
    if from == 19 {
        // Core tables alone do not establish the source's authoritative gate
        // and capacity history. Refuse an unsupported schema19 before issuing
        // any migration token, as the former same-version upgrade did.
        let _ = reviewed_runtime_schema_upgrade(&conn)?;
    } else if from == 20 && !reviewed_schema20_runtime_compatible(&conn) {
        return Err(BeadsError::Config(
            "schema20 source does not have the reviewed runtime layout; preserve the original database and inspect its schema before migrating".to_owned(),
        ));
    }
    let legacy_v15_conversion = legacy_v15
        .then(|| legacy_v15_projection(&conn, true, true, true, true))
        .transpose()?;
    let legacy_v4_conversion = (from == 4)
        .then(|| legacy_v4::projection(&conn, true, target))
        .transpose()?;
    let content_hash_refresh_profile = hash_refresh::plan_profile(&conn, from)?;
    let issue_count = query_count(&conn, "SELECT COUNT(*) FROM issues")?;
    let gate_result_history_created = !named_table_exists(&conn, "gate_result_history")?;
    let application_id = query_application_id(&conn)?;
    close_connection(conn)?;

    let mut forecast = MigrationForecast {
        from_version: from,
        to_version: target,
        content_hash_rows_rebuilt: if matches!(from, 4 | 13) {
            usize::try_from(issue_count).map_err(|_| {
                BeadsError::internal(format!(
                    "issue count {issue_count} cannot be represented on this platform"
                ))
            })?
        } else {
            0
        },
        gate_result_history_created,
        gate_reporter_columns_added: from < 20,
        comment_revisions_added: true,
        prerequisites_column_added: from < 18,
        dependency_type_key_added: from < 19 && !legacy_v15,
        legacy_v15_conversion,
        legacy_v4_conversion,
        content_hash_refresh_profile,
        schema19_runtime_upgrade: None,
        schema19_preservation: None,
        application_id: Some(application_id),
        post_migration_maintenance: true,
    };
    if matches!(from, 19 | 20) {
        let preservation =
            capture_reviewed_state_preservation(db_path, &forecast)?.ok_or_else(|| {
                BeadsError::internal("schema19 plan omitted its preservation witness")
            })?;
        forecast.schema19_preservation = Some(Schema19PreservationProfile {
            profile: SCHEMA19_PRESERVATION_PROFILE.to_owned(),
            source_sha256: schema19_preservation_digest(
                &preservation,
                SCHEMA19_PRESERVATION_PROFILE,
            )?,
        });
    }
    let plan_token = compute_plan_token(&database_path, &logical_witness, &forecast)?;
    let schema19_note = (from == 19).then(|| schema19_plan_note(target, &forecast));

    Ok(MigrationPlanReceipt {
        schema_version: PLAN_SCHEMA.to_string(),
        eligible: true,
        database_path,
        from_version: from,
        to_version: target,
        raw_witness,
        logical_witness,
        forecast: Some(forecast),
        apply_command: Some(format!(
            "br doctor migrate-schema apply --plan-token {plan_token}"
        )),
        plan_token: Some(plan_token),
        note: if from == 4 {
            "the released schema4 profile preserves every existing record and hidden rowid, \
             appends the named defaulted columns, and creates empty auxiliary tables. Only \
             derived issue content hashes change; dirty markers and export receipts remain \
             exact. The token binds the complete projected destination before candidate \
             construction, installation, recovery, and undo"
                .to_string()
        } else if from == 13 {
            "the schema13 hash refresh preserves every existing dirty marker and export receipt, \
             including raw values and hidden rowids. Only derived issue hashes change to their \
             strictly decoded values; the versioned forecast binds this behavior into the token. \
             Apply retains the complete original SQLite family and verifies the exact projected \
             state before installation, recovery, and undo"
                .to_string()
        } else if let Some(note) = schema19_note {
            note
        } else if integrity_clean {
            "review the forecast and retain this receipt; apply will recompute the complete \
             logical witness and refuse semantic drift, then back up the current raw SQLite \
             family before migration and mandatory post-migration page maintenance"
                .to_string()
        } else {
            "the supported source schema has a repairable page-layout diagnostic; review the \
             forecast and retain this receipt. Apply will recompute the complete logical witness, \
             back up the current raw SQLite family, migrate it, run mandatory page-layout \
             maintenance, and require a clean fresh-connection integrity check"
                .to_string()
        },
    })
}

/// The plan note for a schema-19 source, built from the planned target and
/// the forecast so it cannot name a different destination or omit an
/// addition the plan makes (#665).
fn schema19_plan_note(target: u32, forecast: &MigrationForecast) -> String {
    let mut additions = Vec::new();
    if forecast.gate_reporter_columns_added {
        additions.push("nullable gate reporter audit fields");
    }
    if forecast.comment_revisions_added {
        additions.push("portable comment revision metadata");
    }
    additions.push("any missing reviewed v0.7.6 runtime additions");
    let additions = match additions.as_slice() {
        [only] => (*only).to_string(),
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
        [] => String::new(),
    };
    format!(
        "the schema-19 to schema-{target} upgrade adds {additions}. Every existing verdict, \
         raw value, hidden rowid, sequence reservation, and operator schema is preserved; \
         historical assignees and overrides remain unknown. The token binds the complete \
         source preservation witness. Replacing only the executable is not a safe downgrade: \
         use receipt-bound undo before further writes or restore the complete pre-upgrade \
         database family"
    )
}

fn emit_plan(plan: &MigrationPlanReceipt, json: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(plan).map_err(BeadsError::Json)?
        );
        return Ok(());
    }
    if plan.eligible {
        println!(
            "Reviewed schema migration: {} -> {}",
            plan.from_version, plan.to_version
        );
        println!(
            "Plan token: {}",
            plan.plan_token.as_deref().unwrap_or_default()
        );
        println!(
            "Apply: {}",
            plan.apply_command.as_deref().unwrap_or_default()
        );
    }
    println!("{}", plan.note);
    Ok(())
}

fn execute_apply(args: &DoctorMigrateSchemaApplyArgs, migration: &MigrationContext) -> Result<()> {
    let (applied, before_dir) = apply_with_plan_token(args.plan_token.trim(), migration)?;
    emit_applied(&applied, args.json, &before_dir)
}

/// Plan and immediately apply the reviewed migration for the database the
/// caller already holds authority over, returning the verified pre-migration
/// recovery bundle directory. Used by the stale-schema heal, which has
/// already audited the upgrade; the plan is still recomputed and token-bound
/// exactly as an operator-driven `plan` + `apply` pair would be.
pub(super) fn plan_and_apply(migration: &MigrationContext) -> Result<PathBuf> {
    let plan = build_observational_plan(&migration.db_path)?;
    let token = plan.plan_token.ok_or_else(|| {
        BeadsError::internal(format!(
            "schema migration is not eligible for this database: {}",
            plan.note
        ))
    })?;
    apply_with_plan_token(&token, migration).map(|(_, before_dir)| before_dir)
}

#[allow(clippy::too_many_lines)]
fn apply_with_plan_token(
    plan_token: &str,
    migration: &MigrationContext,
) -> Result<(AppliedMigrationReceipt, PathBuf)> {
    if plan_token.is_empty() {
        return Err(BeadsError::internal(
            "schema migration apply requires a non-empty --plan-token",
        ));
    }
    refuse_apply_during_unfinished_undo(&migration.beads_dir, &migration.db_path)?;
    // The br writer byte does not conflict with SQLite's native locks. Keep
    // sole-opener, engine-namespace and native exclusion from the first source
    // observation through installation/rollback and applied receipt durability.
    // Every live database inspection below runs against a verified private copy.
    let mut exclusion = exclude_migration_openers(migration)?;
    // Resume can also install a retained candidate. Check the actual database
    // filesystem before either a fresh migration or a recovery path can write.
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    verify_migration_exchange_support(&migration.db_path, exchange_database_paths)?;
    if let Some(resumed) = resume_commit_ready_migration(plan_token, migration, &mut exclusion)? {
        return Ok(resumed);
    }
    let plan = build_observational_plan(&migration.db_path)?;
    let Some(recomputed_token) = plan.plan_token.as_deref() else {
        return Err(BeadsError::internal(
            "schema migration apply refused because no migration is currently eligible",
        ));
    };
    if !constant_time_text_eq(recomputed_token, plan_token) {
        return Err(BeadsError::internal(format!(
            "schema migration plan token is stale or belongs to a different database state \
             (provided {plan_token}, recomputed {recomputed_token}); run \
             `br doctor migrate-schema plan` again"
        )));
    }
    let forecast = plan
        .forecast
        .clone()
        .ok_or_else(|| BeadsError::internal("eligible migration plan omitted its forecast"))?;

    let run_id = allocate_run_id(&migration.beads_dir)?;
    let run_dir = migration_runs_root(&migration.beads_dir).join(&run_id);
    let before_dir = run_dir.join("before");
    ensure_new_directory(&before_dir)?;
    copy_family_to_backup(&migration.db_path, &before_dir, &plan.raw_witness)?;
    verify_backup_family(&migration.db_path, &before_dir, &plan.raw_witness)?;

    let marked_at = Utc::now().to_rfc3339();
    let prepared = PreparedMigrationReceipt {
        schema_version: PREPARED_SCHEMA.to_string(),
        run_id: run_id.clone(),
        database_path: plan.database_path.clone(),
        plan_token: recomputed_token.to_string(),
        marked_at: marked_at.clone(),
        forecast: forecast.clone(),
        raw_before: plan.raw_witness.clone(),
        logical_before: plan.logical_witness.clone(),
    };
    write_json_new(&run_dir.join("prepared.json"), &prepared)?;
    let prepared_receipt_sha256 = file_sha256(&run_dir.join("prepared.json"))?;
    sync_directory(&run_dir)?;

    migration.write_authority.verify_database_authority()?;
    let mut failed_stage: Option<String> = None;
    let migration_result = apply_reviewed_migration(
        &migration.db_path,
        &forecast,
        &marked_at,
        &run_dir,
        &plan.raw_witness,
        &migration.write_authority,
        &mut failed_stage,
        &mut exclusion,
    );
    let authority_result = migration.write_authority.verify_database_authority();
    let authority_verified_after = authority_result.is_ok();
    let migration_result = match (migration_result, authority_result) {
        (Ok(effects), Ok(())) => Ok(effects),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(authority_error)) => {
            // The maintenance pipeline itself completed; the stage it last
            // entered would misattribute this post-apply authority failure.
            mark_stage(&mut failed_stage, "post-apply-authority-verification");
            Err(authority_error)
        }
        (Err(error), Err(authority_error)) => Err(BeadsError::WithContext {
            context: format!(
                "reviewed schema migration failed and its database authority could not be \
                 re-verified afterward ({authority_error})"
            ),
            source: Box::new(error),
        }),
    };
    let effects = match migration_result {
        Ok(effects) => effects,
        Err(error) => {
            let failed = FailedMigrationReceipt {
                schema_version: FAILED_SCHEMA.to_string(),
                run_id: run_id.clone(),
                database_path: plan.database_path,
                plan_token: recomputed_token.to_string(),
                marked_at,
                error: error.to_string(),
                failed_stage,
                raw_before: plan.raw_witness,
                logical_before: plan.logical_witness,
                raw_observed_after_failure: raw_family_witness(&migration.db_path).ok(),
                logical_observed_after_failure: authority_verified_after
                    .then(|| {
                        with_migration_read_snapshot(&migration.db_path, |snapshot, _| {
                            logical_witness(snapshot)
                        })
                        .ok()
                    })
                    .flatten(),
            };
            write_json_new(&run_dir.join("failed.json"), &failed)?;
            return Err(BeadsError::WithContext {
                context: format!(
                    "reviewed schema migration run {run_id} failed; the verified pre-state \
                     remains at {}",
                    before_dir.display()
                ),
                source: Box::new(error),
            });
        }
    };

    let mut attestation_errors = Vec::new();
    // Deliberate cross-type comparison: the forecast promises maintenance
    // (`post_migration_maintenance`) and the effects attest completion
    // (`post_migration_maintenance_completed`).
    let maintenance_matches_forecast =
        effects.post_migration_maintenance_completed == forecast.post_migration_maintenance;
    if effects.from_version != forecast.from_version
        || effects.to_version != forecast.to_version
        || effects.content_hash_rows_rebuilt != forecast.content_hash_rows_rebuilt
        || effects.gate_result_history_created != forecast.gate_result_history_created
        || effects.gate_reporter_columns_added != forecast.gate_reporter_columns_added
        || effects.comment_revisions_added != forecast.comment_revisions_added
        || effects.prerequisites_column_added != forecast.prerequisites_column_added
        || effects.dependency_type_key_added != forecast.dependency_type_key_added
        || effects.legacy_v15_tables_converted != forecast.legacy_v15_conversion.is_some()
        || effects.schema19_runtime_upgrade != forecast.schema19_runtime_upgrade
        || !maintenance_matches_forecast
    {
        attestation_errors.push(format!(
            "committed effects differ from the reviewed forecast \
             (forecast={forecast:?}, effects={effects:?})"
        ));
    }

    let (logical_after, canonical_after) =
        match with_migration_read_snapshot(&migration.db_path, |snapshot, _| {
            Ok((
                logical_witness(snapshot)?,
                current_runtime_shape_is_canonical(snapshot)?,
            ))
        }) {
            Ok((witness, canonical)) => (Some(witness), Some(canonical)),
            Err(error) => {
                attestation_errors.push(format!(
                    "could not capture the committed logical and runtime witnesses: {error}"
                ));
                (None, None)
            }
        };
    let raw_after = match raw_family_witness(&migration.db_path) {
        Ok(witness) => Some(witness),
        Err(error) => {
            attestation_errors.push(format!(
                "could not capture the committed raw witness: {error}"
            ));
            None
        }
    };
    if let Some(logical_after) = logical_after.as_ref()
        && (logical_after.user_version != forecast.to_version
            || !integrity_check_is_clean(&logical_after.integrity_check))
    {
        attestation_errors.push(format!(
            "committed logical witness did not attest target version {} and integrity=ok",
            forecast.to_version
        ));
    }
    if canonical_after == Some(false) {
        attestation_errors.push(
            "committed database does not have the canonical current runtime shape".to_string(),
        );
    }
    let attested = attestation_errors.is_empty();
    let applied = AppliedMigrationReceipt {
        schema_version: APPLIED_SCHEMA.to_string(),
        run_id: run_id.clone(),
        database_path: plan.database_path,
        plan_token: recomputed_token.to_string(),
        prepared_receipt_sha256,
        marked_at,
        forecast,
        effects,
        raw_before: plan.raw_witness,
        logical_before: plan.logical_witness,
        raw_after,
        logical_after,
        attested,
        attestation_errors,
        undo_command: format!("br doctor migrate-schema undo {run_id}"),
    };
    let commit_ready: CommitReadyMigrationReceipt = read_json(&run_dir.join("commit-ready.json"))?;
    validate_applied_against_commit_ready(&applied, &commit_ready, &run_dir)?;
    verify_excluded_migration_path(&exclusion, &migration.db_path)?;
    write_json_new(&run_dir.join("applied.json"), &applied)?;
    sync_directory(&run_dir)?;

    if !applied.attested {
        return Err(BeadsError::internal(format!(
            "schema migration run {run_id} committed but failed post-commit attestation: {}; \
             an undo-capable applied receipt was persisted at {}; run `{}` before further \
             tracker writes",
            applied.attestation_errors.join("; "),
            run_dir.join("applied.json").display(),
            applied.undo_command
        )));
    }

    Ok((applied, before_dir))
}

fn emit_applied(applied: &AppliedMigrationReceipt, json: bool, before_dir: &Path) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&applied).map_err(BeadsError::Json)?
        );
    } else {
        println!(
            "Applied reviewed schema migration {} -> {} (run {})",
            applied.forecast.from_version, applied.forecast.to_version, applied.run_id
        );
        println!("Undo: {}", applied.undo_command);
        println!("Recovery bundle: {}", before_dir.display());
    }
    Ok(())
}

fn persist_commit_ready_marker(
    run_dir: &Path,
    db_path: &Path,
    logical_after: &LogicalDatabaseWitness,
    effects: ReviewedSchemaMigrationEffectsReceipt,
) -> Result<()> {
    let prepared_path = run_dir.join("prepared.json");
    let prepared_receipt_sha256 = file_sha256(&prepared_path)?;
    let prepared: PreparedMigrationReceipt = read_json(&prepared_path)?;
    let run_id = run_dir
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| BeadsError::internal("schema migration run directory has no UTF-8 name"))?;
    if prepared.run_id != run_id || prepared.database_path != db_path.display().to_string() {
        return Err(BeadsError::internal(
            "prepared schema-migration receipt does not name its commit-ready run and database",
        ));
    }
    let marker = CommitReadyMigrationReceipt {
        schema_version: COMMIT_READY_SCHEMA.to_string(),
        run_id: prepared.run_id.clone(),
        database_path: prepared.database_path.clone(),
        plan_token: prepared.plan_token.clone(),
        prepared_receipt_sha256,
        marked_at: prepared.marked_at.clone(),
        forecast: prepared.forecast.clone(),
        effects,
        raw_before: prepared.raw_before.clone(),
        logical_before: prepared.logical_before.clone(),
        logical_after: logical_after.clone(),
    };
    validate_commit_ready_marker(&marker, run_dir)?;
    let marker_path = run_dir.join("commit-ready.json");
    write_json_new(&marker_path, &marker)?;
    let persisted: CommitReadyMigrationReceipt = read_json(&marker_path)?;
    validate_commit_ready_marker(&persisted, run_dir)?;
    if persisted != marker {
        return Err(BeadsError::internal(
            "persisted schema-migration commit-ready marker changed during read-back",
        ));
    }
    Ok(())
}

fn validate_commit_ready_marker(
    marker: &CommitReadyMigrationReceipt,
    run_dir: &Path,
) -> Result<()> {
    validate_raw_family_witness(&marker.raw_before)?;
    hash_refresh::preserves_bookkeeping(&marker.forecast)?;
    validate_schema19_preservation_profile(&marker.forecast)?;
    let run_id = run_dir
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| BeadsError::internal("schema migration run directory has no UTF-8 name"))?;
    if marker.schema_version != COMMIT_READY_SCHEMA || marker.run_id != run_id {
        return Err(BeadsError::internal(format!(
            "invalid schema-migration commit-ready marker in {}",
            run_dir.display()
        )));
    }
    let prepared_path = run_dir.join("prepared.json");
    let prepared_sha256 = file_sha256(&prepared_path)?;
    let prepared: PreparedMigrationReceipt = read_json(&prepared_path)?;
    if prepared.schema_version != PREPARED_SCHEMA
        || !constant_time_text_eq(&prepared_sha256, &marker.prepared_receipt_sha256)
        || prepared.run_id != marker.run_id
        || prepared.database_path != marker.database_path
        || !constant_time_text_eq(&prepared.plan_token, &marker.plan_token)
        || prepared.marked_at != marker.marked_at
        || prepared.forecast != marker.forecast
        || prepared.raw_before != marker.raw_before
        || prepared.logical_before != marker.logical_before
    {
        return Err(BeadsError::internal(format!(
            "schema-migration commit-ready marker in {} is not bound to its prepared receipt",
            run_dir.display()
        )));
    }
    let recomputed_token = compute_plan_token(
        &marker.database_path,
        &marker.logical_before,
        &marker.forecast,
    )?;
    // The effects receipt records whether maintenance completed, while the
    // forecast records whether that maintenance was required.
    let maintenance_completion_disagrees_with_forecast =
        marker.effects.post_migration_maintenance_completed
            != marker.forecast.post_migration_maintenance;
    if !constant_time_text_eq(&recomputed_token, &marker.plan_token)
        || marker.effects.from_version != marker.forecast.from_version
        || marker.effects.to_version != marker.forecast.to_version
        || marker.effects.content_hash_rows_rebuilt != marker.forecast.content_hash_rows_rebuilt
        || marker.effects.gate_result_history_created != marker.forecast.gate_result_history_created
        || marker.effects.gate_reporter_columns_added != marker.forecast.gate_reporter_columns_added
        || marker.effects.comment_revisions_added != marker.forecast.comment_revisions_added
        || marker.effects.prerequisites_column_added != marker.forecast.prerequisites_column_added
        || marker.effects.dependency_type_key_added != marker.forecast.dependency_type_key_added
        || marker.effects.legacy_v15_tables_converted
            != marker.forecast.legacy_v15_conversion.is_some()
        || marker.effects.schema19_runtime_upgrade != marker.forecast.schema19_runtime_upgrade
        || maintenance_completion_disagrees_with_forecast
        || marker.logical_after.user_version != marker.forecast.to_version
        || !integrity_check_is_clean(&marker.logical_after.integrity_check)
    {
        return Err(BeadsError::internal(format!(
            "schema-migration commit-ready marker in {} has inconsistent effects or witnesses",
            run_dir.display()
        )));
    }
    Ok(())
}

fn persist_preinstall_restored_marker(
    run_dir: &Path,
    marker: &CommitReadyMigrationReceipt,
    raw_restored: RawFamilyWitness,
    logical_restored: LogicalDatabaseWitness,
) -> Result<()> {
    let receipt = PreinstallRestoredMigrationReceipt {
        schema_version: PREINSTALL_RESTORED_SCHEMA.to_owned(),
        run_id: marker.run_id.clone(),
        database_path: marker.database_path.clone(),
        plan_token: marker.plan_token.clone(),
        commit_ready_receipt_sha256: file_sha256(&run_dir.join("commit-ready.json"))?,
        failed_receipt_sha256: file_sha256(&run_dir.join("failed.json"))?,
        raw_restored,
        logical_restored,
    };
    validate_preinstall_restored_marker(&receipt, marker, run_dir)?;
    let path = run_dir.join("preinstall-restored.json");
    write_json_new(&path, &receipt)?;
    let persisted = read_json(&path)?;
    validate_preinstall_restored_marker(&persisted, marker, run_dir)?;
    if persisted != receipt {
        return Err(BeadsError::internal(
            "persisted pre-install restoration receipt changed during read-back",
        ));
    }
    Ok(())
}

/// Validate historical completion without requiring today's live tracker to
/// remain the restored generation. A later reviewed apply or ordinary write
/// must not be fenced by an earlier failure that has already been recovered.
fn validate_preinstall_restored_marker(
    receipt: &PreinstallRestoredMigrationReceipt,
    marker: &CommitReadyMigrationReceipt,
    run_dir: &Path,
) -> Result<()> {
    validate_commit_ready_marker(marker, run_dir)?;
    validate_raw_family_witness(&receipt.raw_restored)?;
    for conflicting in ["applied.json", "undo-prepared.json", "undone.json"] {
        if secure_file_metadata(&run_dir.join(conflicting))?.is_some() {
            return Err(BeadsError::internal(format!(
                "pre-install restoration receipt in {} conflicts with {conflicting}",
                run_dir.display()
            )));
        }
    }
    if receipt.schema_version != PREINSTALL_RESTORED_SCHEMA
        || receipt.run_id != marker.run_id
        || receipt.database_path != marker.database_path
        || !constant_time_text_eq(&receipt.plan_token, &marker.plan_token)
        || !constant_time_text_eq(
            &receipt.commit_ready_receipt_sha256,
            &file_sha256(&run_dir.join("commit-ready.json"))?,
        )
        || !constant_time_text_eq(
            &receipt.failed_receipt_sha256,
            &file_sha256(&run_dir.join("failed.json"))?,
        )
        || receipt.raw_restored != marker.raw_before
        || receipt.logical_restored != marker.logical_before
    {
        return Err(BeadsError::internal(format!(
            "pre-install restoration receipt in {} is not bound to its retained receipts and exact original generation",
            run_dir.display()
        )));
    }
    let failed = read_json(&run_dir.join("failed.json"))?;
    validate_failed_against_commit_ready(&failed, marker, run_dir)
}

#[allow(clippy::too_many_lines)]
fn resume_commit_ready_migration(
    plan_token: &str,
    migration: &MigrationContext,
    exclusion: &mut DatabaseReplacementExclusion,
) -> Result<Option<(AppliedMigrationReceipt, PathBuf)>> {
    let root = migration_runs_root(&migration.beads_dir);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(BeadsError::Io(error)),
    };
    let database_path = migration.db_path.display().to_string();
    let mut matched = Vec::new();
    for entry in entries {
        let entry = entry.map_err(BeadsError::Io)?;
        let file_type = entry.file_type().map_err(BeadsError::Io)?;
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let run_dir = entry.path();
        let marker_path = run_dir.join("commit-ready.json");
        if secure_file_metadata(&marker_path)?.is_none() {
            continue;
        }
        let marker: CommitReadyMigrationReceipt = read_json(&marker_path)?;
        validate_commit_ready_marker(&marker, &run_dir)?;
        if marker.database_path != database_path
            || !constant_time_text_eq(&marker.plan_token, plan_token)
        {
            continue;
        }
        matched.push((run_dir, marker));
    }
    matched.sort_by(|left, right| left.1.run_id.cmp(&right.1.run_id));
    let Some((run_dir, marker)) = matched.pop() else {
        return Ok(None);
    };
    let before_dir = run_dir.join("before");
    verify_backup_family(&migration.db_path, &before_dir, &marker.raw_before)?;

    let restored_path = run_dir.join("preinstall-restored.json");
    if secure_file_metadata(&restored_path)?.is_some() {
        let restored = read_json(&restored_path)?;
        validate_preinstall_restored_marker(&restored, &marker, &run_dir)?;
        return Ok(None);
    }
    let applied_path = run_dir.join("applied.json");
    if secure_file_metadata(&applied_path)?.is_some() {
        // A completed run has consumed its plan token: the token binds a plan
        // to the database state it was computed from, and that state no
        // longer exists after the apply. Re-reporting success here would let
        // a scripted re-apply believe it performed a migration, so while the
        // live database still carries this run's applied generation the
        // re-apply refuses and directs the caller to re-plan. After an undo
        // the live database is a different generation again, the token
        // legitimately re-derives from the restored state, and the completed
        // run no longer speaks for it — fall through to a fresh apply.
        let applied: AppliedMigrationReceipt = read_json(&applied_path)?;
        validate_applied_against_commit_ready(&applied, &marker, &run_dir)?;
        let (logical_live, projection_unchanged) =
            with_migration_read_snapshot(&migration.db_path, |snapshot, _| {
                Ok((
                    logical_witness(snapshot).ok(),
                    verify_retained_migration_preservation(
                        snapshot,
                        &run_dir,
                        &applied.raw_before,
                        &applied.forecast,
                    )
                    .is_ok(),
                ))
            })?;
        let raw_live = raw_family_witness(&migration.db_path)?;
        if require_unchanged_applied_state(
            &applied,
            &raw_live,
            logical_live.as_ref(),
            &applied.run_id,
            projection_unchanged,
        )
        .is_ok()
        {
            return Err(BeadsError::internal(format!(
                "schema migration plan token was already consumed by completed run {}; \
                 run `br doctor migrate-schema plan` again for the current database state",
                applied.run_id
            )));
        }
        return Ok(None);
    }

    migration.write_authority.verify_database_authority()?;
    verify_excluded_migration_path(exclusion, &migration.db_path)?;
    let raw_live_before_logical_probe = raw_family_witness(&migration.db_path)?;
    let original_main = component_for_suffix(&marker.raw_before, "")?;
    let live_main = component_for_suffix(&raw_live_before_logical_probe, "")?;
    let main_still_matches_original = live_main.present == original_main.present
        && live_main.length == original_main.length
        && live_main.sha256 == original_main.sha256;
    if raw_live_before_logical_probe == marker.raw_before || main_still_matches_original {
        let raw_live = restore_interrupted_preinstall_family(
            &migration.db_path,
            &before_dir,
            &run_dir.join("maintenance-displaced"),
            &marker.raw_before,
            &migration.write_authority,
        )?;
        let logical_live = with_migration_read_snapshot(&migration.db_path, |snapshot, _| {
            logical_witness(snapshot)
        })?;
        migration.write_authority.verify_database_authority()?;
        let raw_live_after_probe = raw_family_witness(&migration.db_path)?;
        if logical_live != marker.logical_before
            || !stable_raw_eq(&raw_live_after_probe, &marker.raw_before)
            || raw_live != marker.raw_before
        {
            return Err(BeadsError::internal(format!(
                "commit-ready schema migration {} could not prove the exact original family \
                 after reconciling an interrupted pre-install state; retained recovery \
                 artifacts at {}",
                marker.run_id,
                run_dir.display()
            )));
        }
        let failed = FailedMigrationReceipt {
            schema_version: FAILED_SCHEMA.to_string(),
            run_id: marker.run_id.clone(),
            database_path: marker.database_path.clone(),
            plan_token: marker.plan_token.clone(),
            marked_at: marker.marked_at.clone(),
            error: "commit-ready migration intent was interrupted before the replacement became live; the original logical generation remains authoritative"
                .to_string(),
            // The interrupting process died without recording its stage; a
            // fabricated marker here would misattribute the interruption.
            failed_stage: None,
            raw_before: marker.raw_before.clone(),
            logical_before: marker.logical_before.clone(),
            raw_observed_after_failure: Some(raw_live_after_probe.clone()),
            logical_observed_after_failure: Some(logical_live.clone()),
        };
        let failed_path = run_dir.join("failed.json");
        if secure_file_metadata(&failed_path)?.is_some() {
            let existing: FailedMigrationReceipt = read_json(&failed_path)?;
            validate_failed_against_commit_ready(&existing, &marker, &run_dir)?;
        } else {
            write_json_new(&failed_path, &failed)?;
        }
        // A pre-existing failure may have recorded a partial family. Preserve
        // those original bytes and separately terminate this recovered intent
        // before a new run can replace the now-verified original generation.
        migration.write_authority.verify_database_authority()?;
        verify_excluded_migration_path(exclusion, &migration.db_path)?;
        persist_preinstall_restored_marker(&run_dir, &marker, raw_live_after_probe, logical_live)?;
        return Ok(None);
    }
    let logical_live = with_migration_read_snapshot(&migration.db_path, |snapshot, _| {
        let logical_live = logical_witness(snapshot)?;
        if logical_live != marker.logical_after {
            return Err(BeadsError::internal(format!(
                "commit-ready schema migration {} cannot be resumed because the live database is \
                 an unrecognized generation; retained all recovery artifacts at {}",
                marker.run_id,
                run_dir.display()
            )));
        }
        verify_retained_migration_preservation(
            snapshot,
            &run_dir,
            &marker.raw_before,
            &marker.forecast,
        )?;
        if !reviewed_target_shape_is_canonical(snapshot, marker.forecast.to_version)? {
            return Err(BeadsError::internal(format!(
                "commit-ready schema migration {} matches logically but not the canonical runtime shape",
                marker.run_id
            )));
        }
        Ok(logical_live)
    })?;
    let raw_live = raw_family_witness(&migration.db_path)?;
    let retained_original_guard = certify_resumed_installed_generation(
        &migration.db_path,
        &before_dir,
        &run_dir,
        &marker,
        &migration.write_authority,
        exclusion,
    )?;
    migration.write_authority.finalize_database_replacement()?;
    let applied = AppliedMigrationReceipt {
        schema_version: APPLIED_SCHEMA.to_string(),
        run_id: marker.run_id.clone(),
        database_path: marker.database_path.clone(),
        plan_token: marker.plan_token.clone(),
        prepared_receipt_sha256: marker.prepared_receipt_sha256.clone(),
        marked_at: marker.marked_at.clone(),
        forecast: marker.forecast.clone(),
        effects: marker.effects,
        raw_before: marker.raw_before.clone(),
        logical_before: marker.logical_before.clone(),
        raw_after: Some(raw_live),
        logical_after: Some(logical_live),
        attested: true,
        attestation_errors: Vec::new(),
        undo_command: format!("br doctor migrate-schema undo {}", marker.run_id),
    };
    validate_applied_against_commit_ready(&applied, &marker, &run_dir)?;
    verify_excluded_migration_path(exclusion, &migration.db_path)?;
    write_json_new(&applied_path, &applied)?;
    sync_directory(&run_dir)?;
    drop(retained_original_guard);
    Ok(Some((applied, before_dir)))
}

fn certify_resumed_installed_generation(
    db_path: &Path,
    before_dir: &Path,
    run_dir: &Path,
    marker: &CommitReadyMigrationReceipt,
    write_authority: &Arc<DatabaseFamilyWriteLock>,
    exclusion: &mut DatabaseReplacementExclusion,
) -> Result<File> {
    verify_backup_family(db_path, before_dir, &marker.raw_before)?;
    write_authority.verify_database_authority()?;
    let displaced_dir = run_dir.join("maintenance-displaced");
    let displaced_metadata = fs::symlink_metadata(&displaced_dir).map_err(BeadsError::Io)?;
    if !displaced_metadata.is_dir() || displaced_metadata.file_type().is_symlink() {
        return Err(BeadsError::internal(format!(
            "schema-migration displaced path is not a real directory: {}",
            displaced_dir.display()
        )));
    }
    let displaced_main = backup_component_path(&displaced_dir, db_path, "")?;
    let candidate_path = maintenance_candidate_path(db_path, run_dir)?;
    let displaced_exists = secure_file_metadata(&displaced_main)?.is_some();
    let candidate_exists = secure_file_metadata(&candidate_path)?.is_some();
    if displaced_exists && candidate_exists {
        return Err(BeadsError::internal(format!(
            "resumed schema migration {} found two possible retained original mains; refusing to choose between {} and {}",
            marker.run_id,
            displaced_main.display(),
            candidate_path.display()
        )));
    }
    let guard = if displaced_exists {
        retain_migration_candidate(exclusion, &displaced_main)?;
        write_authority.lock_database_replacement_candidate(&displaced_main)?
    } else if candidate_exists {
        retain_migration_candidate(exclusion, &candidate_path)?;
        let guard = write_authority.lock_database_replacement_candidate(&candidate_path)?;
        write_authority.verify_locked_database_replacement_candidate(&candidate_path, &guard)?;
        rename_path_no_replace(&candidate_path, &displaced_main)?;
        write_authority.verify_locked_database_replacement_candidate(&displaced_main, &guard)?;
        guard
    } else {
        return Err(BeadsError::internal(format!(
            "resumed schema migration {} has no retained original main database",
            marker.run_id
        )));
    };
    write_authority.verify_locked_database_replacement_candidate(&displaced_main, &guard)?;
    let retained_logical =
        with_migration_read_snapshot(&displaced_main, |snapshot, _| logical_witness(snapshot))?;
    if retained_logical != marker.logical_before {
        return Err(BeadsError::internal(format!(
            "resumed schema migration {} retained an unrecognized displaced generation at {}",
            marker.run_id,
            displaced_main.display()
        )));
    }
    sync_directory(before_dir)?;
    sync_directory(&displaced_dir)?;
    if let Some(parent) = db_path.parent() {
        sync_directory(parent)?;
    }
    sync_directory(run_dir)?;
    write_authority.verify_locked_database_replacement_candidate(&displaced_main, &guard)?;
    write_authority.verify_database_authority()?;
    Ok(guard)
}

fn restore_interrupted_preinstall_family(
    db_path: &Path,
    before_dir: &Path,
    displaced_dir: &Path,
    expected: &RawFamilyWitness,
    write_authority: &Arc<DatabaseFamilyWriteLock>,
) -> Result<RawFamilyWitness> {
    write_authority.verify_database_authority()?;
    let expected_main = component_for_suffix(expected, "")?;
    let live_main = family_component_path(db_path, "");
    let live_main_metadata = secure_file_metadata(&live_main)?.ok_or_else(|| {
        BeadsError::internal("interrupted schema migration no longer has a live main database")
    })?;
    verify_component_bytes(&live_main, &live_main_metadata, expected_main)?;
    let displaced_main = backup_component_path(displaced_dir, db_path, "")?;
    if secure_file_metadata(&displaced_main)?.is_some() {
        return Err(BeadsError::internal(format!(
            "interrupted schema migration already displaced its original main database to {}; \
             refusing to classify it as a pre-install state",
            displaced_main.display()
        )));
    }

    for component in expected
        .components
        .iter()
        .filter(|component| !component.suffix.is_empty())
    {
        let live = family_component_path(db_path, &component.suffix);
        let displaced = backup_component_path(displaced_dir, db_path, &component.suffix)?;
        let live_metadata = secure_file_metadata(&live)?;
        let displaced_metadata = secure_file_metadata(&displaced)?;
        if !component.present {
            if live_metadata.is_some() {
                return Err(BeadsError::internal(format!(
                    "interrupted schema migration found an unexpected live sidecar {}; \
                     refusing to remove or overwrite it",
                    live.display()
                )));
            }
            continue;
        }
        if let Some(metadata) = live_metadata {
            verify_component_bytes(&live, &metadata, component)?;
            continue;
        }
        if let Some(metadata) = displaced_metadata
            && verify_component_bytes(&displaced, &metadata, component).is_ok()
        {
            rename_path_no_replace(&displaced, &live)?;
            let restored_metadata = secure_file_metadata(&live)?.ok_or_else(|| {
                BeadsError::internal(format!(
                    "interrupted schema-migration sidecar disappeared after restoration: {}",
                    live.display()
                ))
            })?;
            verify_component_bytes(&live, &restored_metadata, component)?;
            set_file_permissions(&live, component.unix_mode)?;
            continue;
        }

        // The live engine may have rewritten a sidecar after prepared.json was
        // captured. Preserve that displaced evidence and restore the exact
        // receipt-bound bytes from the immutable recovery bundle.
        let backup = backup_component_path(before_dir, db_path, &component.suffix)?;
        copy_verified_restore_component_new(&backup, &live, component)?;
    }
    if let Some(parent) = db_path.parent() {
        sync_directory(parent)?;
    }
    match fs::symlink_metadata(displaced_dir) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            sync_directory(displaced_dir)?;
        }
        Ok(_) => {
            return Err(BeadsError::internal(format!(
                "schema-migration displaced path is not a real directory: {}",
                displaced_dir.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(BeadsError::Io(error)),
    }
    write_authority.verify_database_authority()?;
    let restored = raw_family_witness(db_path)?;
    if restored != *expected {
        return Err(BeadsError::internal(
            "interrupted schema migration did not restore the exact receipt-bound raw family",
        ));
    }
    Ok(restored)
}

fn validate_failed_against_commit_ready(
    failed: &FailedMigrationReceipt,
    marker: &CommitReadyMigrationReceipt,
    run_dir: &Path,
) -> Result<()> {
    if failed.schema_version != FAILED_SCHEMA
        || failed.run_id != marker.run_id
        || failed.database_path != marker.database_path
        || !constant_time_text_eq(&failed.plan_token, &marker.plan_token)
        || failed.marked_at != marker.marked_at
        || failed.raw_before != marker.raw_before
        || failed.logical_before != marker.logical_before
    {
        return Err(BeadsError::internal(format!(
            "failed schema-migration receipt in {} is inconsistent with its commit-ready marker",
            run_dir.display()
        )));
    }
    Ok(())
}

fn validate_applied_against_commit_ready(
    applied: &AppliedMigrationReceipt,
    marker: &CommitReadyMigrationReceipt,
    run_dir: &Path,
) -> Result<()> {
    if secure_file_metadata(&run_dir.join("preinstall-restored.json"))?.is_some() {
        return Err(BeadsError::internal(format!(
            "applied schema-migration receipt in {} conflicts with a pre-install restoration receipt",
            run_dir.display()
        )));
    }
    validate_commit_ready_marker(marker, run_dir)?;
    let raw_after = applied.raw_after.as_ref().ok_or_else(|| {
        BeadsError::internal(format!(
            "applied schema-migration receipt in {} omits its raw committed witness",
            run_dir.display()
        ))
    })?;
    validate_raw_family_witness(raw_after)?;
    if applied.schema_version != APPLIED_SCHEMA
        || applied.run_id != marker.run_id
        || applied.database_path != marker.database_path
        || !constant_time_text_eq(&applied.plan_token, &marker.plan_token)
        || !constant_time_text_eq(
            &applied.prepared_receipt_sha256,
            &marker.prepared_receipt_sha256,
        )
        || applied.marked_at != marker.marked_at
        || applied.forecast != marker.forecast
        || applied.effects != marker.effects
        || applied.raw_before != marker.raw_before
        || applied.logical_before != marker.logical_before
        || applied.logical_after.as_ref() != Some(&marker.logical_after)
    {
        return Err(BeadsError::internal(format!(
            "applied schema-migration receipt in {} is inconsistent with its commit-ready marker",
            run_dir.display()
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_reviewed_migration(
    db_path: &Path,
    forecast: &MigrationForecast,
    marked_at: &str,
    run_dir: &Path,
    raw_before: &RawFamilyWitness,
    write_authority: &Arc<DatabaseFamilyWriteLock>,
    failed_stage: &mut Option<String>,
    exclusion: &mut DatabaseReplacementExclusion,
) -> Result<ReviewedSchemaMigrationEffectsReceipt> {
    run_post_migration_maintenance(
        db_path,
        forecast,
        marked_at,
        run_dir,
        raw_before,
        write_authority,
        failed_stage,
        exclusion,
    )
}

/// Record the maintenance/install stage now being entered so a failure
/// anywhere inside it lands in the failure receipt as `failed_stage`.
fn mark_stage(failed_stage: &mut Option<String>, stage: &str) {
    *failed_stage = Some(stage.to_string());
}

/// Extract the unquoted canonical index name from one statement returned by
/// `canonical_index_creation_statements`.
///
/// Every current canonical index uses the fail-closed
/// `CREATE [UNIQUE] INDEX IF NOT EXISTS <name>` spelling. Keeping this parser
/// next to the reviewed migration makes the ownership boundary explicit: the
/// maintenance pass may re-spell only those named indexes and must leave every
/// other explicit index (including extension-schema indexes) untouched.
fn canonical_index_name(statement: &str) -> Result<&str> {
    let create_line = statement
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("CREATE INDEX ") || line.starts_with("CREATE UNIQUE INDEX "))
        .ok_or_else(|| {
            BeadsError::internal(
                "canonical index statement did not contain a CREATE INDEX declaration",
            )
        })?;
    let mut tokens = create_line.split_ascii_whitespace();
    if tokens.next() != Some("CREATE") {
        return Err(BeadsError::internal(
            "canonical index statement did not begin with CREATE",
        ));
    }
    let mut token = tokens.next();
    if token == Some("UNIQUE") {
        token = tokens.next();
    }
    if token != Some("INDEX")
        || tokens.next() != Some("IF")
        || tokens.next() != Some("NOT")
        || tokens.next() != Some("EXISTS")
    {
        return Err(BeadsError::internal(
            "canonical index statement did not use CREATE [UNIQUE] INDEX IF NOT EXISTS",
        ));
    }
    let name = tokens
        .next()
        .ok_or_else(|| BeadsError::internal("canonical index statement omitted its index name"))?;
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err(BeadsError::internal(format!(
            "canonical index statement used an unsupported quoted or non-ASCII name: {name}"
        )));
    }
    Ok(name)
}

/// Build the VACUUM candidate from a disposable copy of the verified recovery
/// snapshot, never from the live database family.
///
/// FrankenSQLite's VACUUM path can rewrite WAL/index state on the source
/// connection. Running it against the authority-held live family made an
/// interrupted migration capable of poisoning the very source it was supposed
/// to preserve (#507). The immutable `before/` bundle remains the rollback
/// authority; a second private copy absorbs every source-side VACUUM mutation.
fn vacuum_candidate_from_private_source(
    db_path: &Path,
    candidate_path: &Path,
    run_dir: &Path,
    raw_before: &RawFamilyWitness,
) -> Result<()> {
    let before_dir = run_dir.join("before");
    verify_backup_family(db_path, &before_dir, raw_before)?;

    let retained_source = backup_component_path(&before_dir, db_path, "")?;
    let private_source_dir = run_dir.join("maintenance-vacuum-source");
    ensure_new_directory(&private_source_dir)?;
    copy_family_to_backup(&retained_source, &private_source_dir, raw_before)?;
    verify_backup_family(&retained_source, &private_source_dir, raw_before)?;
    sync_directory(&private_source_dir)?;
    sync_directory(run_dir)?;

    let private_source = backup_component_path(&private_source_dir, &retained_source, "")?;
    let source_conn = Connection::open(private_source.to_string_lossy().into_owned())?;
    let escaped_path = candidate_path.to_string_lossy().replace('\'', "''");
    let candidate_result = (|| {
        // Repeat write admission on the verified private source, before any
        // candidate is created. This also protects old prepared receipts and
        // the equal-version maintenance branch, which performs no schema DDL
        // but can relocate root pages and reserialize pending-merge witnesses.
        refuse_schema_repair_during_pending_merge(&source_conn)?;
        source_conn
            .execute(&format!("VACUUM INTO '{escaped_path}'"))
            .map(|_| ())
            .map_err(BeadsError::Database)
    })();
    let close_result = close_connection(source_conn);
    match (candidate_result, close_result) {
        (Err(error), _) | (Ok(()), Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn run_post_migration_maintenance(
    db_path: &Path,
    forecast: &MigrationForecast,
    marked_at: &str,
    run_dir: &Path,
    raw_before: &RawFamilyWitness,
    write_authority: &Arc<DatabaseFamilyWriteLock>,
    failed_stage: &mut Option<String>,
    exclusion: &mut DatabaseReplacementExclusion,
) -> Result<ReviewedSchemaMigrationEffectsReceipt> {
    // An old receipt may recognize an already-installed generation for undo,
    // but cannot authorize another candidate using destructive v13 semantics.
    hash_refresh::require_fresh_profile(forecast)?;
    let from = forecast.from_version;
    let to = forecast.to_version;
    mark_stage(failed_stage, "source-witness");
    write_authority.verify_database_authority()?;
    verify_excluded_migration_path(exclusion, db_path)?;
    let (source_logical, source_preservation, source_permissions_witness) =
        with_migration_read_snapshot(db_path, |snapshot, raw| {
            verify_reviewed_profile(snapshot, forecast, true)?;
            Ok((
                logical_witness(snapshot)?,
                capture_reviewed_state_preservation(snapshot, forecast)?,
                raw.clone(),
            ))
        })?;
    if source_permissions_witness != *raw_before {
        return Err(BeadsError::SyncConflict {
            message: "Schema-migration source differs from the verified recovery family before candidate construction"
                .to_owned(),
        });
    }
    let source_unix_mode = component_for_suffix(&source_permissions_witness, "")?.unix_mode;
    // Build and migrate a replacement database without mutating the live
    // family.  The live main file and sidecars remain the rollback authority
    // until the fully attested candidate is atomically installed below.
    mark_stage(failed_stage, "vacuum-candidate");
    let candidate_path = maintenance_candidate_path(db_path, run_dir)?;
    require_absent_family(&candidate_path)?;
    vacuum_candidate_from_private_source(db_path, &candidate_path, run_dir, raw_before)?;

    let effects = if from == to && forecast.schema19_runtime_upgrade.is_none() {
        ReviewedSchemaMigrationEffectsReceipt {
            from_version: from,
            to_version: to,
            content_hash_rows_rebuilt: 0,
            gate_result_history_created: false,
            gate_reporter_columns_added: false,
            comment_revisions_added: false,
            prerequisites_column_added: false,
            dependency_type_key_added: false,
            legacy_v15_tables_converted: false,
            schema19_runtime_upgrade: None,
            post_migration_maintenance_completed: false,
        }
    } else {
        mark_stage(failed_stage, "candidate-schema-migration");
        let conn = Connection::open(candidate_path.to_string_lossy().into_owned())?;
        conn.execute("PRAGMA foreign_keys = ON")?;
        conn.execute("BEGIN IMMEDIATE")?;
        let result = (|| {
            if let Some(upgrade) = forecast.schema19_runtime_upgrade {
                apply_reviewed_runtime_schema_upgrade_in_transaction(&conn, upgrade)?;
                return Ok(ReviewedSchemaMigrationEffectsReceipt {
                    from_version: from,
                    to_version: to,
                    content_hash_rows_rebuilt: 0,
                    gate_result_history_created: false,
                    gate_reporter_columns_added: false,
                    comment_revisions_added: false,
                    prerequisites_column_added: false,
                    dependency_type_key_added: false,
                    legacy_v15_tables_converted: false,
                    schema19_runtime_upgrade: Some(upgrade),
                    post_migration_maintenance_completed: false,
                });
            }
            if forecast.legacy_v15_conversion.is_some() {
                apply_reviewed_legacy_v15_core_conversion_in_transaction(&conn)?;
            }
            run_reviewed_schema_migration_steps_in_transaction(&conn, from, to, marked_at)
                .map(ReviewedSchemaMigrationEffectsReceipt::from)
        })();
        let result = match result {
            Ok(effects) => match conn.execute("COMMIT") {
                Ok(_) => Ok(effects),
                Err(error) => {
                    let _ = conn.execute("ROLLBACK");
                    Err(BeadsError::Database(error))
                }
            },
            Err(error) => {
                let _ = conn.execute("ROLLBACK");
                Err(error)
            }
        };
        close_connection(conn)?;
        let mut effects = result?;
        effects.legacy_v15_tables_converted = forecast.legacy_v15_conversion.is_some();
        effects.comment_revisions_added |= forecast
            .legacy_v15_conversion
            .as_ref()
            .is_some_and(|projection| projection.comment_revisions_added);
        effects
    };

    mark_stage(failed_stage, "candidate-maintenance");
    let candidate_conn = Connection::open(candidate_path.to_string_lossy().into_owned())?;
    let maintenance_result = (|| {
        // The engine's VACUUM INTO re-serializes DDL text while rebuilding
        // sqlite_master (comments stripped, predicates re-parenthesized), so
        // the candidate's index spellings no longer token-match the canonical
        // schema and the shape attestation below would refuse an otherwise
        // correct migration. Index DDL is derived state: drop each canonical
        // index and re-execute its CREATE INDEX statement so the
        // candidate carries the exact SCHEMA_SQL spelling. Do not sweep every
        // explicit index in sqlite_master: indexes on non-br extension tables
        // are part of the operator's schema and must survive this migration
        // with both their DDL and enforcement intact.
        // The same re-serialization also mangles the issues table's CHECK
        // constraint spellings, which `issues_required_checks_canonical`
        // token-compares. A table's declaration text can only be corrected by
        // rebuilding it; the canonical rebuild is the same machinery runtime
        // schema repair uses, gated so a candidate whose text survived intact
        // skips the extra copy.
        if !crate::storage::schema::issues_required_checks_canonical(&candidate_conn) {
            crate::storage::schema::rebuild_issues_table(&candidate_conn)?;
        }
        let canonical_index_statements =
            crate::storage::schema::canonical_index_creation_statements();
        for statement in &canonical_index_statements {
            let name = canonical_index_name(statement)?;
            candidate_conn.execute(&format!("DROP INDEX IF EXISTS {}", quote_identifier(name)))?;
        }
        for statement in canonical_index_statements {
            candidate_conn.execute(statement)?;
        }
        candidate_conn.execute("REINDEX")?;
        candidate_conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")?;
        Ok(())
    })();
    let close_result = close_connection(candidate_conn);
    match (maintenance_result, close_result) {
        (Err(error), _) | (Ok(()), Err(error)) => return Err(error),
        (Ok(()), Ok(())) => {}
    }

    mark_stage(failed_stage, "candidate-durability");
    set_file_permissions(&candidate_path, source_unix_mode)?;
    // The durability barrier must hold a WRITABLE handle: Windows
    // `FlushFileBuffers` demands write access, so syncing through a read-only
    // `File::open` handle fails deterministically with `ERROR_ACCESS_DENIED`
    // (os error 5) on NTFS — the issue #443/#446 failure. POSIX fsync accepts
    // either mode, so opening read+write changes nothing elsewhere.
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(&candidate_path)
        .and_then(|file| file.sync_all())
        .map_err(|error| BeadsError::WithContext {
            context: format!(
                "could not make the schema-migration candidate durable at {}",
                candidate_path.display()
            ),
            source: Box::new(BeadsError::Io(error)),
        })?;
    if let Some(parent) = candidate_path.parent() {
        sync_directory(parent)?;
    }

    mark_stage(failed_stage, "candidate-attestation");
    verify_reviewed_profile(&candidate_path, forecast, false)?;
    let candidate_logical = logical_witness(&candidate_path)?;
    verify_reviewed_state_preservation(&candidate_path, source_preservation.as_ref(), true)?;
    let candidate_matches_reviewed_operation =
        if from == to && forecast.schema19_runtime_upgrade.is_none() {
            logical_witnesses_match_except_integrity(&source_logical, &candidate_logical)
        } else {
            candidate_logical.user_version == to
                && reviewed_target_shape_is_canonical(&candidate_path, to)?
        };
    if !integrity_check_is_clean(&candidate_logical.integrity_check)
        || !candidate_matches_reviewed_operation
    {
        return Err(BeadsError::internal(format!(
            "copy-on-write migration candidate did not attest the reviewed operation \
             (from={from}, to={to}, source integrity={:?}, candidate integrity={:?}, source \
             contents={}, candidate contents={}); the candidate is retained at {}",
            source_logical.integrity_check,
            candidate_logical.integrity_check,
            source_logical.contents_sha256,
            candidate_logical.contents_sha256,
            candidate_path.display()
        )));
    }

    verify_excluded_migration_path(exclusion, db_path)?;
    let source_raw = raw_family_witness(db_path)?;
    if source_raw != source_permissions_witness {
        return Err(BeadsError::internal(format!(
            "live database changed while the copy-on-write migration candidate was prepared; \
             refusing installation and retaining the candidate at {}",
            candidate_path.display()
        )));
    }
    let candidate_raw = raw_family_witness(&candidate_path)?;
    // Protect the replacement inode before its first exposure at the live
    // name. Retain both generations through post-install checks and rollback.
    retain_migration_candidate(exclusion, &candidate_path)?;
    if raw_family_witness(&candidate_path)? != candidate_raw {
        return Err(BeadsError::SyncConflict {
            message: "Schema-migration candidate changed before replacement exclusion was acquired"
                .to_owned(),
        });
    }
    mark_stage(failed_stage, "candidate-sidecar-retention");
    let candidate_sidecars_dir = run_dir.join("maintenance-candidate-sidecars");
    move_present_sidecars_new(
        &candidate_path,
        &candidate_sidecars_dir,
        &candidate_raw,
        "candidate-sidecar-retention",
    )?;
    mark_stage(failed_stage, "commit-ready-marker");
    let mut committed_effects = effects;
    committed_effects.post_migration_maintenance_completed = true;
    persist_commit_ready_marker(run_dir, db_path, &candidate_logical, committed_effects)?;

    mark_stage(failed_stage, "lock-replacement-candidate");
    let replacement_lock = write_authority.lock_database_replacement_candidate(&candidate_path)?;
    mark_stage(failed_stage, "displace-live-sidecars");
    let displaced_dir = run_dir.join("maintenance-displaced");
    ensure_new_directory(&displaced_dir)?;
    move_present_sidecars_new(
        db_path,
        &displaced_dir,
        &source_raw,
        "displace-live-sidecars",
    )?;
    let displaced_main = backup_component_path(&displaced_dir, db_path, "")?;
    mark_stage(failed_stage, "install-compacted-candidate");
    if let Err(failure) = install_compacted_candidate(
        &candidate_path,
        db_path,
        &displaced_main,
        replacement_lock,
        write_authority,
    ) {
        let CompactedInstallFailure {
            disposition,
            error,
            stage,
        } = failure;
        if let Some(stage) = stage {
            mark_stage(failed_stage, stage);
        }
        if disposition == CompactedInstallFailureDisposition::LiveStateUncertain {
            return Err(BeadsError::WithContext {
                context: format!(
                    "compacted database installation stopped with an uncertain live-main \
                     disposition; retained the original sidecars at {} instead of mixing \
                     database generations",
                    displaced_dir.display()
                ),
                source: error,
            });
        }
        let rollback = restore_present_sidecars(
            db_path,
            &displaced_dir,
            &source_raw,
            "rollback-restore-live-sidecars",
        );
        return match rollback {
            Ok(()) => Err(*error),
            Err(rollback_error) => Err(BeadsError::internal(format!(
                "compacted database installation failed ({error}); restoring retained sidecars \
                 also failed ({rollback_error})"
            ))),
        };
    }
    mark_stage(failed_stage, "post-install-verification");
    let post_install_result = (|| {
        verify_excluded_migration_path(exclusion, db_path)?;
        verify_backup_family(db_path, &displaced_dir, &source_raw)?;
        let installed_logical = with_migration_read_snapshot(db_path, |snapshot, _| {
            verify_reviewed_profile(snapshot, forecast, false)?;
            verify_reviewed_state_preservation(snapshot, source_preservation.as_ref(), true)?;
            logical_witness(snapshot)
        })?;
        if installed_logical != candidate_logical {
            return Err(BeadsError::internal(format!(
                "installed compacted database did not match its attested candidate \
                 (installed integrity={:?}, candidate integrity={:?})",
                installed_logical.integrity_check, candidate_logical.integrity_check
            )));
        }
        // Every child directory has already synced its own entries. This final
        // parent barrier must still precede replacement finalization so a
        // failure remains rollback-capable under the retained original lock.
        sync_directory(run_dir)
    })();
    if let Err(error) = post_install_result {
        return Err(rollback_after_compacted_install_failure(
            db_path,
            &displaced_main,
            &displaced_dir,
            &source_raw,
            run_dir,
            write_authority,
            error,
        ));
    }

    mark_stage(failed_stage, "finalize-replacement");
    if let Err(error) = write_authority.finalize_database_replacement() {
        return Err(rollback_after_compacted_install_failure(
            db_path,
            &displaced_main,
            &displaced_dir,
            &source_raw,
            run_dir,
            write_authority,
            error,
        ));
    }
    Ok(committed_effects)
}

fn logical_witnesses_match_except_integrity(
    left: &LogicalDatabaseWitness,
    right: &LogicalDatabaseWitness,
) -> bool {
    left.user_version == right.user_version
        && left.schema_sha256 == right.schema_sha256
        && left.contents_sha256 == right.contents_sha256
        && left.tables == right.tables
}

fn maintenance_candidate_path(db_path: &Path, run_dir: &Path) -> Result<PathBuf> {
    let run_id = run_dir
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| BeadsError::internal("schema migration run directory has no UTF-8 name"))?;
    validate_run_id(run_id)?;
    let database_name = db_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| BeadsError::internal("database path has no UTF-8 file name"))?;
    Ok(db_path.with_file_name(format!(".{database_name}.schema-migration-{run_id}.vacuum")))
}

fn require_absent_family(base_path: &Path) -> Result<()> {
    for suffix in FAMILY_SUFFIXES {
        let path = family_component_path(base_path, suffix);
        if secure_file_metadata(&path)?.is_some() {
            return Err(BeadsError::internal(format!(
                "refusing to overwrite retained schema-migration candidate {}",
                path.display()
            )));
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn rename_path_no_replace(source: &Path, destination: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    match renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        Err(error) if error == rustix::io::Errno::EXIST => Err(BeadsError::SyncConflict {
            message: format!(
                "refusing to overwrite schema-migration artifact {}",
                destination.display()
            ),
        }),
        Err(error) => Err(BeadsError::Io(std::io::Error::from(error))),
    }
}

#[cfg(windows)]
fn rename_path_no_replace(source: &Path, destination: &Path) -> Result<()> {
    match crate::sync::rename_path_no_replace_windows(source, destination) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(BeadsError::SyncConflict {
                message: format!(
                    "refusing to overwrite schema-migration artifact {}",
                    destination.display()
                ),
            })
        }
        Err(error) => Err(BeadsError::Io(error)),
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    windows
)))]
fn rename_path_no_replace(_source: &Path, _destination: &Path) -> Result<()> {
    Err(BeadsError::Config(
        "this platform does not provide the atomic no-replace rename required by reviewed schema migration"
            .to_string(),
    ))
}

/// Retry budget for Windows open-handle rename contention: ten attempts with
/// linearly growing pauses of `45ms * attempt` (~2s total sleep).
const FILE_CONTENTION_RETRY_ATTEMPTS: u32 = 10;
const FILE_CONTENTION_RETRY_STEP: std::time::Duration = std::time::Duration::from_millis(45);

/// Whether an error is the Windows-specific transient refusal to rename a
/// file that another process still holds open without `FILE_SHARE_DELETE`:
/// `ERROR_ACCESS_DENIED` (os error 5) or `ERROR_SHARING_VIOLATION` (os error
/// 32), typically from an antivirus scanner, search indexer, or backup agent
/// briefly touching the SQLite family (issue #443/#446). Only these two codes
/// are retriable; everything else is a real failure.
#[cfg(windows)]
fn is_windows_file_contention(error: &BeadsError) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match error {
        BeadsError::Io(io_error) => matches!(
            io_error.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        ),
        _ => false,
    }
}

#[cfg(not(windows))]
const fn is_windows_file_contention(_error: &BeadsError) -> bool {
    false
}

/// No-replace rename hardened against transient Windows sharing conflicts.
///
/// On non-Windows platforms the contention classifier never matches, so this
/// is a transparent passthrough to [`rename_path_no_replace`] with behavior
/// identical to calling it directly.
fn rename_stage_no_replace(stage: &str, source: &Path, destination: &Path) -> Result<()> {
    retry_through_file_contention(
        stage,
        source,
        destination,
        std::thread::sleep,
        is_windows_file_contention,
        || rename_path_no_replace(source, destination),
    )
}

/// Run `operation` up to [`FILE_CONTENTION_RETRY_ATTEMPTS`] times, sleeping
/// between attempts, while `is_transient` classifies the failure as Windows
/// open-handle contention. Any other error returns unchanged on the attempt
/// that produced it; an exhausted budget names the stage and both paths so
/// the failure receipt pinpoints the blocked rename.
fn retry_through_file_contention<S, C, F>(
    stage: &str,
    source: &Path,
    destination: &Path,
    mut sleep: S,
    is_transient: C,
    mut operation: F,
) -> Result<()>
where
    S: FnMut(std::time::Duration),
    C: Fn(&BeadsError) -> bool,
    F: FnMut() -> Result<()>,
{
    let mut attempt: u32 = 1;
    loop {
        let error = match operation() {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        if !is_transient(&error) {
            return Err(error);
        }
        if attempt >= FILE_CONTENTION_RETRY_ATTEMPTS {
            return Err(BeadsError::WithContext {
                context: format!(
                    "schema-migration stage {stage} could not rename {} to {} after {attempt} \
                     attempts; another process still holds the file open without delete sharing",
                    source.display(),
                    destination.display()
                ),
                source: Box::new(error),
            });
        }
        sleep(FILE_CONTENTION_RETRY_STEP.saturating_mul(attempt));
        attempt += 1;
    }
}

fn move_present_sidecars_new(
    source_base: &Path,
    destination_dir: &Path,
    expected: &RawFamilyWitness,
    stage: &str,
) -> Result<()> {
    let present_sidecars = expected
        .components
        .iter()
        .filter(|component| component.present && !component.suffix.is_empty())
        .collect::<Vec<_>>();
    if present_sidecars.is_empty() {
        return Ok(());
    }
    ensure_directory(destination_dir)?;
    let rollback_stage = format!("{stage}-rollback");
    let mut moved = Vec::with_capacity(present_sidecars.len());
    for component in present_sidecars {
        let source = family_component_path(source_base, &component.suffix);
        let prepared_move = (|| {
            let destination =
                backup_component_path(destination_dir, source_base, &component.suffix)?;
            let metadata = secure_file_metadata(&source)?.ok_or_else(|| {
                BeadsError::internal(format!(
                    "schema-migration sidecar disappeared before retention: {}",
                    source.display()
                ))
            })?;
            verify_component_bytes(&source, &metadata, component)?;
            Ok(destination)
        })();
        let destination = match prepared_move {
            Ok(destination) => destination,
            Err(error) => {
                let rollback =
                    restore_moved_components(source_base, destination_dir, &moved, &rollback_stage);
                return match rollback {
                    Ok(()) => Err(error),
                    Err(rollback_error) => Err(BeadsError::internal(format!(
                        "could not prepare schema-migration sidecar move for {} ({error}); \
                         rollback of prior moves also failed ({rollback_error})",
                        source.display()
                    ))),
                };
            }
        };
        if let Err(error) = rename_stage_no_replace(stage, &source, &destination) {
            let rollback =
                restore_moved_components(source_base, destination_dir, &moved, &rollback_stage);
            return match rollback {
                Ok(()) => Err(error),
                Err(rollback_error) => Err(BeadsError::internal(format!(
                    "could not retain schema-migration sidecar {} ({error}); rollback of prior \
                     sidecar moves also failed: {rollback_error}",
                    source.display()
                ))),
            };
        }
        moved.push((*component).clone());
        let moved_verification = (|| {
            let moved_metadata = secure_file_metadata(&destination)?.ok_or_else(|| {
                BeadsError::internal(format!(
                    "schema-migration sidecar disappeared after retention: {}",
                    destination.display()
                ))
            })?;
            verify_component_bytes(&destination, &moved_metadata, component)
        })();
        if let Err(error) = moved_verification {
            let rollback =
                restore_moved_components(source_base, destination_dir, &moved, &rollback_stage);
            return match rollback {
                Ok(()) => Err(error),
                Err(rollback_error) => Err(BeadsError::internal(format!(
                    "retained schema-migration sidecar {} failed its post-move witness \
                     ({error}); rollback also failed ({rollback_error})",
                    destination.display()
                ))),
            };
        }
    }
    let sync_result = if let Some(parent) = source_base.parent() {
        sync_directory(parent).and_then(|()| sync_directory(destination_dir))
    } else {
        sync_directory(destination_dir)
    };
    if let Err(error) = sync_result {
        let rollback =
            restore_moved_components(source_base, destination_dir, &moved, &rollback_stage);
        return match rollback {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(BeadsError::internal(format!(
                "retained schema-migration sidecars could not be made durable ({error}); \
                 rollback also failed ({rollback_error})"
            ))),
        };
    }
    Ok(())
}

fn restore_moved_components(
    destination_base: &Path,
    source_dir: &Path,
    components: &[RawComponentWitness],
    stage: &str,
) -> Result<()> {
    for component in components.iter().rev() {
        let source = backup_component_path(source_dir, destination_base, &component.suffix)?;
        let destination = family_component_path(destination_base, &component.suffix);
        let source_metadata = secure_file_metadata(&source)?.ok_or_else(|| {
            BeadsError::internal(format!(
                "retained schema-migration component disappeared before restoration: {}",
                source.display()
            ))
        })?;
        verify_component_bytes(&source, &source_metadata, component)?;
        rename_stage_no_replace(stage, &source, &destination)?;
        let restored_metadata = secure_file_metadata(&destination)?.ok_or_else(|| {
            BeadsError::internal(format!(
                "schema-migration component disappeared after restoration: {}",
                destination.display()
            ))
        })?;
        verify_component_bytes(&destination, &restored_metadata, component)?;
    }
    if let Some(parent) = destination_base.parent() {
        sync_directory(parent)?;
    }
    sync_directory(source_dir)
}

fn restore_present_sidecars(
    destination_base: &Path,
    source_dir: &Path,
    expected: &RawFamilyWitness,
    stage: &str,
) -> Result<()> {
    let components = expected
        .components
        .iter()
        .filter(|component| component.present && !component.suffix.is_empty())
        .cloned()
        .collect::<Vec<_>>();
    restore_moved_components(destination_base, source_dir, &components, stage)
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn exchange_database_paths(left: &Path, right: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    renameat_with(CWD, left, CWD, right, RenameFlags::EXCHANGE)
        .map_err(|error| BeadsError::Io(std::io::Error::from(error)))
}

/// Some shared filesystems report a successful EXCHANGE but perform an
/// ordinary replacement instead. Detect that on disposable files before an
/// exchange can unlink a live database generation. The existing installation
/// witnesses remain necessary: this probe does not prove future atomicity.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn verify_migration_exchange_support<F>(db_path: &Path, exchange: F) -> Result<()>
where
    F: FnOnce(&Path, &Path) -> Result<()>,
{
    use rustix::fs::{FlockOperation, flock};
    use std::os::unix::fs::MetadataExt;

    let parent = db_path
        .parent()
        .ok_or_else(|| BeadsError::Config("migration database has no parent directory".into()))?;
    let probe = tempfile::Builder::new()
        .prefix(".br-schema-exchange-")
        .tempdir_in(parent)?;
    let outcome = (|| -> Result<()> {
        let first_path = probe.path().join("first");
        let second_path = probe.path().join("second");
        let mut first = open_private_file_new(&first_path)?;
        let mut second = open_private_file_new(&second_path)?;
        first.write_all(b"first exchange probe")?;
        second.write_all(b"second exchange probe")?;
        for file in [&first, &second] {
            flock(file, FlockOperation::NonBlockingLockExclusive).map_err(std::io::Error::from)?;
        }
        let identity = |metadata: &fs::Metadata| (metadata.dev(), metadata.ino());
        let first_before = identity(&first.metadata()?);
        let second_before = identity(&second.metadata()?);
        let database_device = fs::symlink_metadata(db_path)?.dev();
        if first_before == second_before
            || first_before.0 != database_device
            || second_before.0 != database_device
        {
            return Err(BeadsError::Config(
                "exchange probe cannot establish distinct files on the database filesystem".into(),
            ));
        }
        exchange(&first_path, &second_path)?;
        let first_after = fs::symlink_metadata(&first_path)?;
        let second_after = fs::symlink_metadata(&second_path)?;
        if !first_after.is_file()
            || !second_after.is_file()
            || identity(&first_after) != second_before
            || identity(&second_after) != first_before
            || identity(&first.metadata()?) != first_before
            || identity(&second.metadata()?) != second_before
        {
            return Err(BeadsError::Config(
                "atomic exchange did not preserve both locked file identities".into(),
            ));
        }
        Ok(())
    })();
    if let Err(error) = outcome {
        let retained = probe.keep();
        return Err(BeadsError::Config(format!(
            "schema migration filesystem exchange preflight failed ({error}); refusing \
             database replacement. Use the native host binary or a native Linux volume \
             instead of an incompatible shared mount. Probe retained at {}",
            retained.display()
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactedInstallFailureDisposition {
    OriginalRestored,
    LiveStateUncertain,
}

#[derive(Debug)]
struct CompactedInstallFailure {
    disposition: CompactedInstallFailureDisposition,
    /// Boxed so this `Err` payload stays under clippy's `result_large_err`
    /// limit: an unboxed `BeadsError` plus the disposition and stage exceed it.
    error: Box<BeadsError>,
    /// The installation-state-machine step whose failure produced this value;
    /// surfaced as `failed_stage` in the failure receipt.
    stage: Option<&'static str>,
}

impl CompactedInstallFailure {
    fn restored(error: BeadsError) -> Self {
        Self {
            disposition: CompactedInstallFailureDisposition::OriginalRestored,
            error: Box::new(error),
            stage: None,
        }
    }

    fn uncertain(error: BeadsError) -> Self {
        Self {
            disposition: CompactedInstallFailureDisposition::LiveStateUncertain,
            error: Box::new(error),
            stage: None,
        }
    }

    fn at_stage(mut self, stage: &'static str) -> Self {
        self.stage = Some(stage);
        self
    }

    fn from_original_state(
        error: BeadsError,
        write_authority: &Arc<DatabaseFamilyWriteLock>,
    ) -> Self {
        match write_authority.verify_database_authority() {
            Ok(()) => Self::restored(error),
            Err(authority_error) => Self::uncertain(BeadsError::WithContext {
                context: format!(
                    "schema-migration installation failed before replacement, but the original \
                     database authority could not be re-verified ({authority_error})"
                ),
                source: Box::new(error),
            }),
        }
    }

    fn after_rollback(error: BeadsError, rollback: Result<()>) -> Self {
        match rollback {
            Ok(()) => Self::restored(error),
            Err(rollback_error) => Self::uncertain(BeadsError::WithContext {
                context: format!(
                    "schema-migration installation failed and rollback could not prove the \
                     original database generation durable and authoritative ({rollback_error})"
                ),
                source: Box::new(error),
            }),
        }
    }
}

impl std::fmt::Display for CompactedInstallFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.error, formatter)
    }
}

fn rollback_installed_main_to_original<F>(
    _candidate_path: &Path,
    db_path: &Path,
    displaced_main: &Path,
    write_authority: &Arc<DatabaseFamilyWriteLock>,
    sync: &mut F,
) -> Result<()>
where
    F: FnMut(&Path) -> Result<()>,
{
    if write_authority.database_target_authority_state()? != DatabaseTargetAuthorityState::Held {
        return Err(BeadsError::SyncConflict {
            message: "refusing schema-migration rollback because the live database is no longer the authority-held replacement"
                .to_string(),
        });
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        exchange_database_paths(db_path, displaced_main)?;
        write_authority.restore_retained_database_inode_after_authorized_replace()?;
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        rename_stage_no_replace(
            "install-rollback-rename-live-to-candidate",
            db_path,
            _candidate_path,
        )?;
        rename_stage_no_replace(
            "install-rollback-rename-displaced-to-live",
            displaced_main,
            db_path,
        )?;
        write_authority.restore_retained_database_inode_after_authorized_replace()?;
    }

    write_authority.verify_database_authority()?;
    if let Some(parent) = db_path.parent() {
        sync(parent)?;
    }
    if let Some(parent) = displaced_main.parent() {
        sync(parent)?;
    }
    Ok(())
}

fn install_compacted_candidate(
    candidate_path: &Path,
    db_path: &Path,
    displaced_main: &Path,
    replacement_lock: File,
    write_authority: &Arc<DatabaseFamilyWriteLock>,
) -> std::result::Result<(), CompactedInstallFailure> {
    install_compacted_candidate_with_sync(
        candidate_path,
        db_path,
        displaced_main,
        replacement_lock,
        write_authority,
        sync_directory,
    )
}

// The branch structure is the installation state machine: each fallible point
// must preserve whether the original generation is proven restored.
#[allow(clippy::too_many_lines)]
fn install_compacted_candidate_with_sync<F>(
    candidate_path: &Path,
    db_path: &Path,
    displaced_main: &Path,
    replacement_lock: File,
    write_authority: &Arc<DatabaseFamilyWriteLock>,
    mut sync: F,
) -> std::result::Result<(), CompactedInstallFailure>
where
    F: FnMut(&Path) -> Result<()>,
{
    let displaced_metadata = match secure_file_metadata(displaced_main) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Err(
                CompactedInstallFailure::from_original_state(error, write_authority)
                    .at_stage("install-preflight"),
            );
        }
    };
    if displaced_metadata.is_some() {
        return Err(CompactedInstallFailure::from_original_state(
            BeadsError::internal(format!(
                "refusing to overwrite retained pre-compaction database {}",
                displaced_main.display()
            )),
            write_authority,
        )
        .at_stage("install-preflight"));
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        if let Err(error) = exchange_database_paths(candidate_path, db_path) {
            return Err(
                CompactedInstallFailure::from_original_state(error, write_authority)
                    .at_stage("install-exchange-candidate-with-live"),
            );
        }
        if let Err(error) =
            write_authority.verify_staged_database_recovery_authority(candidate_path)
        {
            let rollback = exchange_database_paths(candidate_path, db_path)
                .and_then(|()| write_authority.verify_database_authority())
                .and_then(|()| db_path.parent().map_or(Ok(()), &mut sync));
            return Err(CompactedInstallFailure::after_rollback(error, rollback)
                .at_stage("install-verify-staged-authority"));
        }
        if let Err(error) = write_authority.adopt_locked_database_replacement(replacement_lock) {
            let rollback = exchange_database_paths(candidate_path, db_path)
                .and_then(|()| {
                    write_authority.restore_retained_database_inode_after_authorized_replace()
                })
                .and_then(|()| write_authority.verify_database_authority())
                .and_then(|()| db_path.parent().map_or(Ok(()), &mut sync));
            return Err(CompactedInstallFailure::after_rollback(error, rollback)
                .at_stage("install-adopt-replacement"));
        }
        if let Err(error) = rename_stage_no_replace(
            "install-rename-candidate-to-displaced",
            candidate_path,
            displaced_main,
        ) {
            let rollback = exchange_database_paths(db_path, candidate_path)
                .and_then(|()| {
                    write_authority.restore_retained_database_inode_after_authorized_replace()
                })
                .and_then(|()| write_authority.verify_database_authority())
                .and_then(|()| db_path.parent().map_or(Ok(()), &mut sync));
            return Err(CompactedInstallFailure::after_rollback(error, rollback)
                .at_stage("install-rename-candidate-to-displaced"));
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        if let Err(error) =
            rename_stage_no_replace("install-rename-live-to-displaced", db_path, displaced_main)
        {
            return Err(
                CompactedInstallFailure::from_original_state(error, write_authority)
                    .at_stage("install-rename-live-to-displaced"),
            );
        }
        if let Err(error) =
            write_authority.verify_staged_database_recovery_authority(displaced_main)
        {
            let rollback = rename_stage_no_replace(
                "install-rollback-rename-displaced-to-live",
                displaced_main,
                db_path,
            )
            .and_then(|()| write_authority.verify_database_authority())
            .and_then(|()| db_path.parent().map_or(Ok(()), &mut sync));
            return Err(CompactedInstallFailure::after_rollback(error, rollback)
                .at_stage("install-verify-staged-authority"));
        }
        if let Err(error) =
            rename_stage_no_replace("install-rename-candidate-to-live", candidate_path, db_path)
        {
            let rollback = rename_stage_no_replace(
                "install-rollback-rename-displaced-to-live",
                displaced_main,
                db_path,
            )
            .and_then(|()| write_authority.verify_database_authority())
            .and_then(|()| db_path.parent().map_or(Ok(()), &mut sync));
            return Err(CompactedInstallFailure::after_rollback(error, rollback)
                .at_stage("install-rename-candidate-to-live"));
        }
        if let Err(error) = write_authority.adopt_locked_database_replacement(replacement_lock) {
            let rollback = rename_stage_no_replace(
                "install-rollback-rename-live-to-candidate",
                db_path,
                candidate_path,
            )
            .and_then(|()| {
                rename_stage_no_replace(
                    "install-rollback-rename-displaced-to-live",
                    displaced_main,
                    db_path,
                )
            })
            .and_then(|()| {
                write_authority.restore_retained_database_inode_after_authorized_replace()
            })
            .and_then(|()| write_authority.verify_database_authority())
            .and_then(|()| db_path.parent().map_or(Ok(()), &mut sync));
            return Err(CompactedInstallFailure::after_rollback(error, rollback)
                .at_stage("install-adopt-replacement"));
        }
    }

    let durability_result = db_path
        .parent()
        .map_or(Ok(()), &mut sync)
        .and_then(|()| displaced_main.parent().map_or(Ok(()), &mut sync));
    if let Err(error) = durability_result {
        let rollback = rollback_installed_main_to_original(
            candidate_path,
            db_path,
            displaced_main,
            write_authority,
            &mut sync,
        );
        return Err(
            CompactedInstallFailure::after_rollback(error, rollback).at_stage("install-durability")
        );
    }
    Ok(())
}

fn rollback_after_compacted_install_failure(
    db_path: &Path,
    displaced_main: &Path,
    displaced_dir: &Path,
    source_raw: &RawFamilyWitness,
    run_dir: &Path,
    write_authority: &Arc<DatabaseFamilyWriteLock>,
    operation_error: BeadsError,
) -> BeadsError {
    let target_state = match write_authority.database_target_authority_state() {
        Ok(state) => state,
        Err(authority_error) => {
            return BeadsError::WithContext {
                context: format!(
                    "schema-migration post-installation validation failed, and the live database \
                     authority could not be classified ({authority_error}); retained the original \
                     family at {} and did not mix generations",
                    displaced_dir.display()
                ),
                source: Box::new(operation_error),
            };
        }
    };
    if target_state != DatabaseTargetAuthorityState::Held {
        return BeadsError::WithContext {
            context: format!(
                "schema-migration post-installation validation failed while the live database \
                 had authority state {target_state:?}; retained the original family at {} and \
                 left the live generation untouched",
                displaced_dir.display()
            ),
            source: Box::new(operation_error),
        };
    }

    let failed_dir = run_dir.join("maintenance-failed-new-family");
    let rollback_result = (|| {
        ensure_new_directory(&failed_dir)?;
        let installed_raw = raw_family_witness(db_path)?;
        move_present_sidecars_new(
            db_path,
            &failed_dir,
            &installed_raw,
            "rollback-quarantine-installed-sidecars",
        )?;
        rollback_compacted_install(db_path, displaced_main, &failed_dir, write_authority)?;
        restore_present_sidecars(
            db_path,
            displaced_dir,
            source_raw,
            "rollback-restore-live-sidecars",
        )?;
        write_authority.verify_database_authority()?;
        let restored_raw = raw_family_witness(db_path)?;
        if restored_raw != *source_raw {
            return Err(BeadsError::internal(
                "schema-migration rollback did not reproduce the attested original database family",
            ));
        }
        Ok(())
    })();

    match rollback_result {
        Ok(()) => BeadsError::WithContext {
            context: format!(
                "schema-migration post-installation validation failed; restored the original \
                 database family and retained the rejected replacement at {}",
                failed_dir.display()
            ),
            source: Box::new(operation_error),
        },
        Err(rollback_error) => BeadsError::WithContext {
            context: format!(
                "schema-migration post-installation validation failed and rollback could not \
                 prove the original family restored ({rollback_error}); recovery artifacts remain \
                 under {}",
                run_dir.display()
            ),
            source: Box::new(operation_error),
        },
    }
}

fn rollback_compacted_install(
    db_path: &Path,
    displaced_main: &Path,
    failed_dir: &Path,
    write_authority: &Arc<DatabaseFamilyWriteLock>,
) -> Result<()> {
    if write_authority.database_target_authority_state()? != DatabaseTargetAuthorityState::Held {
        return Err(BeadsError::SyncConflict {
            message: "refusing to roll back a compacted database that is no longer the authority-held live generation"
                .to_string(),
        });
    }
    ensure_directory(failed_dir)?;
    let failed_main = backup_component_path(failed_dir, db_path, "")?;
    if secure_file_metadata(&failed_main)?.is_some() {
        return Err(BeadsError::internal(format!(
            "refusing to overwrite retained failed compacted database {}",
            failed_main.display()
        )));
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        exchange_database_paths(db_path, displaced_main)?;
        write_authority.restore_retained_database_inode_after_authorized_replace()?;
        rename_path_no_replace(displaced_main, &failed_main)?;
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        rename_stage_no_replace("rollback-quarantine-installed-main", db_path, &failed_main)?;
        rename_stage_no_replace("rollback-restore-displaced-main", displaced_main, db_path)?;
        write_authority.restore_retained_database_inode_after_authorized_replace()?;
    }

    if let Some(parent) = db_path.parent() {
        sync_directory(parent)?;
    }
    sync_directory(failed_dir)
}

fn execute_undo_preview(
    args: &DoctorMigrateSchemaUndoArgs,
    beads_dir: &Path,
    db_path: &Path,
) -> Result<()> {
    let receipt = build_undo_preview(args, beads_dir, db_path)?;
    emit_undo(&receipt, args.json)
}

/// Validate the same receipt chain, retained backup and live preservation
/// proof as undo, while keeping every engine open and temporary proof outside
/// the tracker. Actual undo repeats all checks under its exclusive authority.
fn build_undo_preview(
    args: &DoctorMigrateSchemaUndoArgs,
    beads_dir: &Path,
    db_path: &Path,
) -> Result<UndoReceipt> {
    validate_run_id(&args.run_id)?;
    let run_dir = migration_runs_root(beads_dir).join(&args.run_id);
    if run_dir.join("undone.json").exists() {
        let receipt: UndoReceipt = read_json(&run_dir.join("undone.json"))?;
        validate_completed_undo_receipt_structure(&receipt, args, beads_dir, db_path)?;
        with_migration_read_snapshot(db_path, |snapshot, raw| {
            validate_completed_undo_live_state(&receipt, &logical_witness(snapshot)?, raw)
        })?;
        return Ok(receipt);
    }
    let applied_path = run_dir.join("applied.json");
    let applied_receipt_sha256 = file_sha256(&applied_path)?;
    let applied: AppliedMigrationReceipt = read_json(&applied_path)?;
    validate_applied_receipt_for_path(&applied, args, db_path, &run_dir)?;
    verify_backup_family(db_path, &run_dir.join("before"), &applied.raw_before)?;
    if run_dir.join("undo-prepared.json").exists() {
        return Err(BeadsError::internal(format!(
            "schema migration undo for run {} is already prepared; rerun without \
             --dry-run to resume it",
            args.run_id
        )));
    }
    with_migration_read_snapshot(db_path, |snapshot, raw| {
        let logical_live = logical_witness(snapshot).ok();
        let projection_unchanged = verify_retained_migration_preservation_at(
            snapshot,
            &run_dir,
            &applied.raw_before,
            &applied.forecast,
            None,
        )
        .is_ok();
        require_unchanged_applied_state(
            &applied,
            raw,
            logical_live.as_ref(),
            &args.run_id,
            projection_unchanged,
        )?;
        let quarantine_id = format!(
            "undo-{}-{}",
            Utc::now().format("%Y%m%dT%H%M%S%.6fZ"),
            std::process::id()
        );
        Ok(UndoReceipt {
            schema_version: UNDO_SCHEMA.to_string(),
            run_id: args.run_id.clone(),
            dry_run: true,
            database_path: db_path.display().to_string(),
            quarantine_path: run_dir
                .join("undo-quarantine")
                .join(quarantine_id)
                .display()
                .to_string(),
            applied_receipt_sha256,
            raw_expected_before: applied.raw_before.clone(),
            logical_expected_before: applied.logical_before.clone(),
            raw_live_before_undo: raw.clone(),
            logical_live_before_undo: logical_live,
            raw_restored: None,
            logical_restored: None,
        })
    })
}

#[allow(
    clippy::too_many_lines,
    reason = "undo is a linear crash-recovery protocol whose operation ordering is safety-critical"
)]
fn execute_undo(args: &DoctorMigrateSchemaUndoArgs, migration: &MigrationContext) -> Result<()> {
    if args.dry_run {
        return execute_undo_preview(args, &migration.beads_dir, &migration.db_path);
    }
    validate_run_id(&args.run_id)?;
    let run_dir = migration_runs_root(&migration.beads_dir).join(&args.run_id);
    if run_dir.join("undone.json").exists() {
        let receipt: UndoReceipt = read_json(&run_dir.join("undone.json"))?;
        validate_completed_undo_receipt(&receipt, args, migration)?;
        return emit_undo(&receipt, args.json);
    }
    let mut exclusion = exclude_migration_openers(migration)?;
    let applied_path = run_dir.join("applied.json");
    let applied_receipt_sha256 = file_sha256(&applied_path)?;
    let applied: AppliedMigrationReceipt = read_json(&applied_path)?;
    validate_applied_receipt(&applied, args, migration, &run_dir)?;

    let before_dir = run_dir.join("before");
    verify_backup_family(&migration.db_path, &before_dir, &applied.raw_before)?;

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    verify_migration_exchange_support(&migration.db_path, exchange_database_paths)?;

    let undo_prepared_path = run_dir.join("undo-prepared.json");
    let mut receipt = if undo_prepared_path.exists() {
        let receipt: UndoReceipt = read_json(&undo_prepared_path)?;
        validate_prepared_undo_receipt(
            &receipt,
            args,
            migration,
            &run_dir,
            &applied_receipt_sha256,
            &applied,
        )?;
        verify_prepared_undo_preservation(
            &migration.db_path,
            &run_dir,
            &receipt,
            &applied.forecast,
        )?;
        receipt
    } else {
        let (logical_live, projection_unchanged) =
            with_migration_read_snapshot(&migration.db_path, |snapshot, _| {
                Ok((
                    logical_witness(snapshot).ok(),
                    verify_retained_migration_preservation(
                        snapshot,
                        &run_dir,
                        &applied.raw_before,
                        &applied.forecast,
                    )
                    .is_ok(),
                ))
            })?;
        // The receipt governs exact quarantine moves. Engine probes use a
        // private copy, leaving the excluded live SHM/WAL generation untouched.
        let raw_live = raw_family_witness(&migration.db_path)?;
        require_unchanged_applied_state(
            &applied,
            &raw_live,
            logical_live.as_ref(),
            &args.run_id,
            projection_unchanged,
        )?;

        let quarantine_id = format!(
            "undo-{}-{}",
            Utc::now().format("%Y%m%dT%H%M%S%.6fZ"),
            std::process::id()
        );
        let quarantine_dir = run_dir.join("undo-quarantine").join(quarantine_id);
        let receipt = UndoReceipt {
            schema_version: UNDO_SCHEMA.to_string(),
            run_id: args.run_id.clone(),
            dry_run: false,
            database_path: migration.db_path.display().to_string(),
            quarantine_path: quarantine_dir.display().to_string(),
            applied_receipt_sha256: applied_receipt_sha256.clone(),
            raw_expected_before: applied.raw_before.clone(),
            logical_expected_before: applied.logical_before.clone(),
            raw_live_before_undo: raw_live,
            logical_live_before_undo: logical_live,
            raw_restored: None,
            logical_restored: None,
        };
        let quarantine_parent = quarantine_dir.parent().ok_or_else(|| {
            BeadsError::internal("schema migration undo quarantine path has no parent")
        })?;
        ensure_directory(quarantine_parent)?;
        set_private_directory_permissions(quarantine_parent)?;
        write_json_new(&undo_prepared_path, &receipt)?;
        receipt
    };

    let quarantine_dir = validate_quarantine_path(&receipt, &run_dir)?;
    if quarantine_dir.exists() {
        ensure_directory(&quarantine_dir)?;
    } else {
        ensure_new_directory(&quarantine_dir)?;
    }
    require_atomic_undo_exchange()?;
    let restored_candidate_dir = run_dir.join("undo-restored-candidate");
    ensure_directory(&restored_candidate_dir)?;
    set_private_directory_permissions(&restored_candidate_dir)?;
    let restored_candidate =
        backup_component_path(&restored_candidate_dir, &migration.db_path, "")?;
    let quarantined_main_guard = install_undo_restored_main_resuming(
        &migration.db_path,
        &before_dir,
        &restored_candidate,
        &quarantine_dir,
        &receipt.raw_live_before_undo,
        &applied.raw_before,
        &migration.write_authority,
        &mut exclusion,
    )?;
    quarantine_live_family_resuming(
        &migration.db_path,
        &quarantine_dir,
        &receipt.raw_live_before_undo,
        &applied.raw_before,
    )?;
    restore_backup_family_resuming(&migration.db_path, &before_dir, &applied.raw_before)?;

    // Prove the byte-for-byte restore before inspecting a private engine copy.
    let raw_restored_exact = raw_family_witness(&migration.db_path)?;
    if raw_restored_exact != applied.raw_before {
        return Err(BeadsError::internal(format!(
            "schema migration undo for run {} did not reproduce the exact receipt-bound raw \
             pre-state; the displaced applied state remains quarantined at {}",
            args.run_id,
            quarantine_dir.display()
        )));
    }
    let logical_restored =
        with_migration_read_snapshot(&migration.db_path, |snapshot, _| logical_witness(snapshot))?;
    let raw_restored_after_probe = raw_family_witness(&migration.db_path)?;
    if logical_restored != applied.logical_before || raw_restored_after_probe != raw_restored_exact
    {
        return Err(BeadsError::internal(format!(
            "schema migration undo for run {} did not reproduce the verified pre-state; \
             the displaced applied state remains quarantined at {}",
            args.run_id,
            quarantine_dir.display()
        )));
    }
    receipt.raw_restored = Some(raw_restored_exact);
    receipt.logical_restored = Some(logical_restored);
    receipt.dry_run = false;
    migration.write_authority.verify_database_authority()?;
    if let Some(parent) = migration.db_path.parent() {
        sync_directory(parent)?;
    }
    sync_directory(&quarantine_dir)?;
    sync_directory(&restored_candidate_dir)?;
    sync_directory(&run_dir)?;
    migration.write_authority.verify_database_authority()?;
    verify_excluded_migration_path(&exclusion, &migration.db_path)?;
    migration.write_authority.finalize_database_replacement()?;
    drop(quarantined_main_guard);
    write_json_new(&run_dir.join("undone.json"), &receipt)?;
    sync_directory(&run_dir)?;
    emit_undo(&receipt, args.json)
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
// Keep one fallible cross-platform call site; unsupported builds fail before
// creating a staged restore or mutating the live namespace.
#[allow(clippy::unnecessary_wraps)]
fn require_atomic_undo_exchange() -> Result<()> {
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn require_atomic_undo_exchange() -> Result<()> {
    Err(BeadsError::Config(
        "schema-migration undo requires an atomic path-exchange primitive on this platform"
            .to_string(),
    ))
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn install_undo_restored_main_resuming(
    db_path: &Path,
    before_dir: &Path,
    restored_candidate: &Path,
    quarantine_dir: &Path,
    applied: &RawFamilyWitness,
    restored: &RawFamilyWitness,
    write_authority: &Arc<DatabaseFamilyWriteLock>,
    exclusion: &mut DatabaseReplacementExclusion,
) -> Result<Option<File>> {
    verify_excluded_migration_path(exclusion, db_path)?;
    let applied_main = component_for_suffix(applied, "")?;
    let restored_main = component_for_suffix(restored, "")?;
    if !applied_main.present || !restored_main.present {
        return Err(BeadsError::internal(
            "schema-migration undo receipts must witness both main database files",
        ));
    }
    // An interrupted undo releases its writer authority. New committed work
    // can then change only the WAL, leaving the applied main byte-identical.
    // Admit the entire sidecar state before exchanging or retaining a main:
    // discovering that drift afterward would leave the restored schema paired
    // with a newer applied-generation WAL. The same classification below also
    // admits sidecars already quarantined or restored by a partial undo.
    for component in applied
        .components
        .iter()
        .filter(|component| !component.suffix.is_empty())
    {
        undo_component_requires_quarantine(db_path, quarantine_dir, component, restored)?;
    }
    let quarantined_main = backup_component_path(quarantine_dir, db_path, "")?;
    let live_metadata = secure_file_metadata(db_path)?
        .ok_or_else(|| BeadsError::internal("schema-migration undo found no live main database"))?;
    let live_matches_applied = component_bytes_match(db_path, &live_metadata, applied_main)?;
    let live_matches_restored = component_bytes_match(db_path, &live_metadata, restored_main)?;

    if let Some(quarantined_metadata) = secure_file_metadata(&quarantined_main)? {
        retain_migration_candidate(exclusion, &quarantined_main)?;
        verify_component_bytes(&quarantined_main, &quarantined_metadata, applied_main)?;
        if !live_matches_restored {
            return Err(BeadsError::internal(
                "schema-migration undo has a quarantined applied main but the live main is not the receipt-bound original",
            ));
        }
        let guard = write_authority.lock_database_replacement_candidate(&quarantined_main)?;
        write_authority.verify_locked_database_replacement_candidate(&quarantined_main, &guard)?;
        write_authority.verify_database_authority()?;
        return Ok(Some(guard));
    }

    if let Some(candidate_metadata) = secure_file_metadata(restored_candidate)? {
        if component_bytes_match(restored_candidate, &candidate_metadata, applied_main)?
            && live_matches_restored
        {
            retain_migration_candidate(exclusion, restored_candidate)?;
            let guard = write_authority.lock_database_replacement_candidate(restored_candidate)?;
            write_authority
                .verify_locked_database_replacement_candidate(restored_candidate, &guard)?;
            write_authority.verify_database_authority()?;
            rename_path_no_replace(restored_candidate, &quarantined_main)?;
            write_authority
                .verify_locked_database_replacement_candidate(&quarantined_main, &guard)?;
            sync_directory(quarantine_dir)?;
            if let Some(parent) = db_path.parent() {
                sync_directory(parent)?;
            }
            return Ok(Some(guard));
        }
        if !component_bytes_match(restored_candidate, &candidate_metadata, restored_main)? {
            return Err(BeadsError::internal(format!(
                "schema-migration undo staging path contains an unrecognized generation: {}",
                restored_candidate.display()
            )));
        }
    } else {
        if !live_matches_applied {
            return Err(BeadsError::internal(
                "schema-migration undo cannot classify the live main database before staging",
            ));
        }
        let backup_main = backup_component_path(before_dir, db_path, "")?;
        copy_verified_restore_component_new(&backup_main, restored_candidate, restored_main)?;
        if let Some(parent) = restored_candidate.parent() {
            sync_directory(parent)?;
        }
    }

    if !live_matches_applied {
        return Err(BeadsError::internal(
            "schema-migration undo staging is prepared, but the live main is no longer the applied generation",
        ));
    }
    write_authority.verify_database_authority()?;
    retain_migration_candidate(exclusion, restored_candidate)?;
    let candidate_metadata = secure_file_metadata(restored_candidate)?
        .ok_or_else(|| BeadsError::internal("schema-migration undo candidate disappeared"))?;
    verify_component_bytes(restored_candidate, &candidate_metadata, restored_main)?;
    let replacement_lock =
        write_authority.lock_database_replacement_candidate(restored_candidate)?;
    write_authority
        .verify_locked_database_replacement_candidate(restored_candidate, &replacement_lock)?;
    exchange_database_paths(restored_candidate, db_path)?;
    if let Err(error) =
        write_authority.verify_staged_database_recovery_authority(restored_candidate)
    {
        let rollback = exchange_database_paths(restored_candidate, db_path)
            .and_then(|()| write_authority.verify_database_authority());
        return match rollback {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(BeadsError::WithContext {
                context: format!(
                    "schema-migration undo rejected a foreign displaced main and rollback could not re-prove the applied authority ({rollback_error})"
                ),
                source: Box::new(error),
            }),
        };
    }
    if let Err(error) = write_authority.adopt_locked_database_replacement(replacement_lock) {
        let rollback = exchange_database_paths(restored_candidate, db_path)
            .and_then(|()| {
                write_authority.restore_retained_database_inode_after_authorized_replace()
            })
            .and_then(|()| write_authority.verify_database_authority());
        return match rollback {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(BeadsError::WithContext {
                context: format!(
                    "schema-migration undo could not adopt its prelocked original and rollback could not re-prove the applied authority ({rollback_error})"
                ),
                source: Box::new(error),
            }),
        };
    }
    rename_path_no_replace(restored_candidate, &quarantined_main)?;
    if let Some(parent) = db_path.parent() {
        sync_directory(parent)?;
    }
    sync_directory(quarantine_dir)?;
    write_authority.verify_database_authority()?;
    Ok(None)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
#[allow(clippy::too_many_arguments)]
fn install_undo_restored_main_resuming(
    _db_path: &Path,
    _before_dir: &Path,
    _restored_candidate: &Path,
    _quarantine_dir: &Path,
    _applied: &RawFamilyWitness,
    _restored: &RawFamilyWitness,
    _write_authority: &Arc<DatabaseFamilyWriteLock>,
    _exclusion: &mut DatabaseReplacementExclusion,
) -> Result<Option<File>> {
    require_atomic_undo_exchange()?;
    unreachable!("unsupported schema-migration undo exchange returned success")
}

fn component_bytes_match(
    path: &Path,
    metadata: &fs::Metadata,
    expected: &RawComponentWitness,
) -> Result<bool> {
    let (length, sha256) = hash_regular_file(path, metadata)?;
    Ok(expected.present
        && expected.length == Some(length)
        && expected.sha256.as_deref() == Some(&sha256))
}

fn validate_applied_receipt(
    applied: &AppliedMigrationReceipt,
    args: &DoctorMigrateSchemaUndoArgs,
    migration: &MigrationContext,
    run_dir: &Path,
) -> Result<()> {
    validate_applied_receipt_for_path(applied, args, &migration.db_path, run_dir)
}

fn validate_applied_receipt_for_path(
    applied: &AppliedMigrationReceipt,
    args: &DoctorMigrateSchemaUndoArgs,
    db_path: &Path,
    run_dir: &Path,
) -> Result<()> {
    validate_applied_receipt_against_prepared(applied, args, db_path, run_dir)?;
    let marker: CommitReadyMigrationReceipt = read_json(&run_dir.join("commit-ready.json"))?;
    validate_applied_against_commit_ready(applied, &marker, run_dir)?;
    Ok(())
}

/// Every check of `validate_applied_receipt_for_path` except the
/// commit-ready marker: the applied receipt itself and its hash chain back
/// to `prepared.json`. Writers from before the marker left no marker to
/// check against (#663).
fn validate_applied_receipt_against_prepared(
    applied: &AppliedMigrationReceipt,
    args: &DoctorMigrateSchemaUndoArgs,
    db_path: &Path,
    run_dir: &Path,
) -> Result<()> {
    validate_raw_family_witness(&applied.raw_before)?;
    validate_schema19_preservation_profile(&applied.forecast)?;
    if let Some(raw_after) = applied.raw_after.as_ref() {
        validate_raw_family_witness(raw_after)?;
    }
    if applied.schema_version != APPLIED_SCHEMA {
        return Err(BeadsError::internal(format!(
            "unsupported applied schema-migration receipt contract {:?}",
            applied.schema_version
        )));
    }
    if applied.run_id != args.run_id {
        return Err(BeadsError::internal(format!(
            "applied receipt run-id mismatch (path={}, receipt={})",
            args.run_id, applied.run_id
        )));
    }
    if applied.database_path != db_path.display().to_string() {
        return Err(BeadsError::internal(format!(
            "schema migration run {} belongs to {}, not {}",
            args.run_id,
            applied.database_path,
            db_path.display()
        )));
    }
    if applied.attested != applied.attestation_errors.is_empty() {
        return Err(BeadsError::internal(format!(
            "schema migration run {} has an internally inconsistent attestation receipt",
            args.run_id
        )));
    }
    if applied.raw_after.is_none() && applied.logical_after.is_none() {
        return Err(BeadsError::internal(format!(
            "schema migration run {} has no committed-state witness and cannot be safely undone",
            args.run_id
        )));
    }

    let recomputed_token = compute_plan_token(
        &applied.database_path,
        &applied.logical_before,
        &applied.forecast,
    )?;
    if !constant_time_text_eq(&recomputed_token, &applied.plan_token) {
        return Err(BeadsError::internal(format!(
            "schema migration run {} has a plan token that does not bind its recorded pre-state",
            args.run_id
        )));
    }

    let prepared_path = run_dir.join("prepared.json");
    let prepared_sha256 = file_sha256(&prepared_path)?;
    if !constant_time_text_eq(&prepared_sha256, &applied.prepared_receipt_sha256) {
        return Err(BeadsError::internal(format!(
            "schema migration run {} failed its prepared-to-applied receipt hash chain",
            args.run_id
        )));
    }
    let prepared: PreparedMigrationReceipt = read_json(&prepared_path)?;
    if prepared.schema_version != PREPARED_SCHEMA
        || prepared.run_id != applied.run_id
        || prepared.database_path != applied.database_path
        || !constant_time_text_eq(&prepared.plan_token, &applied.plan_token)
        || prepared.marked_at != applied.marked_at
        || prepared.forecast != applied.forecast
        || prepared.raw_before != applied.raw_before
        || prepared.logical_before != applied.logical_before
    {
        return Err(BeadsError::internal(format!(
            "schema migration run {} has inconsistent prepared and applied receipts",
            args.run_id
        )));
    }
    Ok(())
}

fn validate_completed_undo_receipt(
    receipt: &UndoReceipt,
    args: &DoctorMigrateSchemaUndoArgs,
    migration: &MigrationContext,
) -> Result<()> {
    validate_completed_undo_receipt_structure(
        receipt,
        args,
        &migration.beads_dir,
        &migration.db_path,
    )?;
    with_migration_read_snapshot(&migration.db_path, |snapshot, raw| {
        validate_completed_undo_live_state(receipt, &logical_witness(snapshot)?, raw)
    })
}

fn validate_completed_undo_receipt_structure(
    receipt: &UndoReceipt,
    args: &DoctorMigrateSchemaUndoArgs,
    beads_dir: &Path,
    db_path: &Path,
) -> Result<()> {
    let quarantine_dir = validate_completed_undo_receipt_chain(receipt, args, beads_dir, db_path)?;
    verify_backup_family(db_path, &quarantine_dir, &receipt.raw_live_before_undo)
}

/// Receipt-only completion proof for startup. Explicit undo additionally
/// verifies the retained quarantine payload and today's live restored family.
fn validate_completed_undo_receipt_chain(
    receipt: &UndoReceipt,
    args: &DoctorMigrateSchemaUndoArgs,
    beads_dir: &Path,
    db_path: &Path,
) -> Result<PathBuf> {
    validate_raw_family_witness(&receipt.raw_expected_before)?;
    validate_raw_family_witness(&receipt.raw_live_before_undo)?;
    let run_dir = migration_runs_root(beads_dir).join(&args.run_id);
    if receipt.schema_version != UNDO_SCHEMA
        || receipt.run_id != args.run_id
        || receipt.database_path != db_path.display().to_string()
        || receipt.dry_run
    {
        return Err(BeadsError::internal(format!(
            "schema migration run {} has an invalid completed undo receipt",
            args.run_id
        )));
    }
    let applied_path = run_dir.join("applied.json");
    let applied_sha256 = file_sha256(&applied_path)?;
    if !constant_time_text_eq(&applied_sha256, &receipt.applied_receipt_sha256) {
        return Err(BeadsError::internal(format!(
            "schema migration run {} failed its applied-to-undo receipt hash chain",
            args.run_id
        )));
    }
    let applied: AppliedMigrationReceipt = read_json(&applied_path)?;
    validate_applied_receipt_for_path(&applied, args, db_path, &run_dir)?;
    let quarantine_dir = validate_quarantine_path(receipt, &run_dir)?;
    let logical_restored = receipt.logical_restored.as_ref().ok_or_else(|| {
        BeadsError::internal(format!(
            "schema migration run {} completed undo receipt omits its logical witness",
            args.run_id
        ))
    })?;
    let raw_restored = receipt.raw_restored.as_ref().ok_or_else(|| {
        BeadsError::internal(format!(
            "schema migration run {} completed undo receipt omits its raw witness",
            args.run_id
        ))
    })?;
    validate_raw_family_witness(raw_restored)?;
    if receipt.raw_expected_before != applied.raw_before
        || receipt.logical_expected_before != applied.logical_before
        || receipt.logical_live_before_undo.as_ref() != applied.logical_after.as_ref()
        || raw_restored != &applied.raw_before
        || logical_restored != &applied.logical_before
    {
        return Err(BeadsError::internal(format!(
            "schema migration run {} has an internally inconsistent completed undo receipt",
            args.run_id
        )));
    }
    Ok(quarantine_dir)
}

fn validate_completed_undo_live_state(
    receipt: &UndoReceipt,
    logical: &LogicalDatabaseWitness,
    raw: &RawFamilyWitness,
) -> Result<()> {
    if receipt.logical_restored.as_ref() != Some(logical)
        || receipt
            .raw_restored
            .as_ref()
            .is_none_or(|expected| !stable_raw_eq(raw, expected))
    {
        return Err(BeadsError::internal(format!(
            "schema migration run {} was previously undone, but the live database family has since changed",
            receipt.run_id
        )));
    }
    Ok(())
}

fn validate_prepared_undo_receipt(
    receipt: &UndoReceipt,
    args: &DoctorMigrateSchemaUndoArgs,
    migration: &MigrationContext,
    run_dir: &Path,
    applied_receipt_sha256: &str,
    applied: &AppliedMigrationReceipt,
) -> Result<()> {
    validate_prepared_undo_receipt_for_path(
        receipt,
        args,
        &migration.db_path,
        run_dir,
        applied_receipt_sha256,
        applied,
    )
}

fn validate_prepared_undo_receipt_for_path(
    receipt: &UndoReceipt,
    args: &DoctorMigrateSchemaUndoArgs,
    db_path: &Path,
    run_dir: &Path,
    applied_receipt_sha256: &str,
    applied: &AppliedMigrationReceipt,
) -> Result<()> {
    validate_raw_family_witness(&receipt.raw_expected_before)?;
    validate_raw_family_witness(&receipt.raw_live_before_undo)?;
    if receipt.schema_version != UNDO_SCHEMA
        || receipt.run_id != args.run_id
        || receipt.dry_run
        || receipt.database_path != db_path.display().to_string()
        || !constant_time_text_eq(&receipt.applied_receipt_sha256, applied_receipt_sha256)
        || receipt.raw_expected_before != applied.raw_before
        || receipt.logical_expected_before != applied.logical_before
        || receipt.raw_restored.is_some()
        || receipt.logical_restored.is_some()
    {
        return Err(BeadsError::internal(format!(
            "schema migration run {} has an invalid or inconsistent prepared undo receipt",
            args.run_id
        )));
    }
    if let Some(expected) = applied.logical_after.as_ref() {
        if receipt.logical_live_before_undo.as_ref() != Some(expected) {
            return Err(BeadsError::internal(format!(
                "schema migration run {} prepared undo does not bind the applied logical state",
                args.run_id
            )));
        }
    } else if let Some(expected) = applied.raw_after.as_ref()
        && !stable_raw_eq(&receipt.raw_live_before_undo, expected)
    {
        return Err(BeadsError::internal(format!(
            "schema migration run {} prepared undo does not bind the fallback applied raw state",
            args.run_id
        )));
    }
    let _ = validate_quarantine_path(receipt, run_dir)?;
    Ok(())
}

/// Recheck historical undo intents against their retained source, even when
/// an interrupted exchange split the applied family across recovery names.
/// Only receipt-matching bytes enter the private family; no retained or live
/// file is opened by the engine or changed while reconstructing this proof.
fn verify_prepared_undo_preservation(
    db_path: &Path,
    run_dir: &Path,
    receipt: &UndoReceipt,
    forecast: &MigrationForecast,
) -> Result<()> {
    validate_raw_family_witness(&receipt.raw_expected_before)?;
    validate_raw_family_witness(&receipt.raw_live_before_undo)?;
    if !component_for_suffix(&receipt.raw_live_before_undo, "")?.present {
        return Err(BeadsError::internal(
            "prepared schema-migration undo omits its applied main database",
        ));
    }
    let quarantine = validate_quarantine_path(receipt, run_dir)?;
    let candidate = run_dir.join("undo-restored-candidate");
    let private = tempfile::Builder::new()
        .prefix("br-prepared-undo-proof-")
        .tempdir()?;
    let private_main = backup_component_path(private.path(), db_path, "")?;
    for component in receipt
        .raw_live_before_undo
        .components
        .iter()
        .filter(|component| component.present)
    {
        let mut locations = vec![
            family_component_path(db_path, &component.suffix),
            backup_component_path(&quarantine, db_path, &component.suffix)?,
        ];
        if component.suffix.is_empty() {
            locations.push(backup_component_path(&candidate, db_path, "")?);
        }
        let mut retained = None;
        for location in locations {
            let Some(metadata) = secure_file_metadata(&location)? else {
                continue;
            };
            if component_bytes_match(&location, &metadata, component)? {
                retained = Some(location);
                break;
            }
        }
        let retained = retained.ok_or_else(|| {
            BeadsError::internal(format!(
                "schema migration run {} cannot verify prepared undo: receipt-bound applied \
                 component {:?} is missing or changed in its live and recovery locations; \
                 preserve all database and recovery files",
                receipt.run_id, component.suffix,
            ))
        })?;
        let destination = backup_component_path(private.path(), db_path, &component.suffix)?;
        copy_regular_file_new(&retained, &destination, None)?;
    }
    // A pathname or payload may change between selection and copying. Verify
    // the entire assembled generation before trusting it as engine input.
    verify_backup_family(&private_main, private.path(), &receipt.raw_live_before_undo)?;
    if let Some(expected) = receipt.logical_live_before_undo.as_ref()
        && &logical_witness(&private_main)? != expected
    {
        return Err(BeadsError::internal(format!(
            "schema migration run {} prepared undo applied family does not match its \
             recorded logical state; preserve all database and recovery files",
            receipt.run_id,
        )));
    }
    verify_retained_migration_preservation_at(
        &private_main,
        run_dir,
        &receipt.raw_expected_before,
        forecast,
        None,
    )
}

fn require_unchanged_applied_state(
    applied: &AppliedMigrationReceipt,
    raw_live: &RawFamilyWitness,
    logical_live: Option<&LogicalDatabaseWitness>,
    run_id: &str,
    projection_unchanged: bool,
) -> Result<()> {
    let unchanged = if let Some(expected) = applied.logical_after.as_ref() {
        logical_live == Some(expected)
    } else {
        applied
            .raw_after
            .as_ref()
            .is_some_and(|expected| stable_raw_eq(raw_live, expected))
    };
    if !unchanged || !projection_unchanged {
        return Err(BeadsError::internal(format!(
            "schema migration undo refused because the live database has changed since run \
             {run_id}; preserving both states is safer than overwriting newer tracker work"
        )));
    }
    Ok(())
}

fn validate_quarantine_path(receipt: &UndoReceipt, run_dir: &Path) -> Result<PathBuf> {
    let quarantine_dir = PathBuf::from(&receipt.quarantine_path);
    let expected_parent = run_dir.join("undo-quarantine");
    if quarantine_dir.parent() != Some(expected_parent.as_path()) {
        return Err(BeadsError::internal(format!(
            "schema migration undo quarantine path escapes its run directory: {}",
            quarantine_dir.display()
        )));
    }
    let quarantine_id = quarantine_dir
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| BeadsError::internal("schema migration undo quarantine id is not UTF-8"))?;
    validate_run_id(quarantine_id)?;
    Ok(quarantine_dir)
}

fn emit_undo(receipt: &UndoReceipt, json: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(receipt).map_err(BeadsError::Json)?
        );
    } else if receipt.dry_run {
        println!(
            "Undo preconditions verified for schema migration run {}",
            receipt.run_id
        );
        println!(
            "Current state would be quarantined at {}",
            receipt.quarantine_path
        );
    } else {
        println!("Undid schema migration run {}", receipt.run_id);
        println!(
            "Displaced applied state retained at {}",
            receipt.quarantine_path
        );
    }
    Ok(())
}

fn current_schema_version() -> Result<u32> {
    u32::try_from(CURRENT_SCHEMA_VERSION).map_err(|_| {
        BeadsError::internal(format!(
            "current schema version {CURRENT_SCHEMA_VERSION} cannot be represented as u32"
        ))
    })
}

fn open_read_only(path: &Path) -> Result<Connection> {
    open_with_flags(
        path.to_string_lossy().as_ref(),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(BeadsError::Database)
}

fn close_connection(conn: Connection) -> Result<()> {
    conn.close().map_err(BeadsError::Database)
}

fn query_user_version(conn: &Connection) -> Result<u32> {
    let row = conn.query_row("PRAGMA user_version")?;
    row.get(0)
        .and_then(SqliteValue::as_integer)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| BeadsError::internal("PRAGMA user_version was not a nonnegative u32"))
}

fn query_application_id(conn: &Connection) -> Result<i64> {
    // Read through the engine's committed snapshot: offset 68 of the main
    // file alone may be stale when the newest page 1 is still in the WAL.
    conn.query_row("PRAGMA main.application_id")?
        .get(0)
        .and_then(SqliteValue::as_integer)
        .ok_or_else(|| BeadsError::internal("PRAGMA application_id was not an integer"))
}

fn require_preserved_application_id(conn: &Connection, expected: i64) -> Result<()> {
    let observed = query_application_id(conn)?;
    if observed != expected {
        return Err(BeadsError::Config(format!(
            "reviewed migration preservation refused: database application_id changed \
             (expected {expected}, observed {observed}); preserve the original database and \
             newer operator metadata instead of installing or restoring a different value"
        )));
    }
    Ok(())
}

fn named_table_exists(conn: &Connection, table: &str) -> Result<bool> {
    let escaped = table.replace('\'', "''");
    let rows = conn.query(&format!(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='{escaped}' LIMIT 1"
    ))?;
    Ok(!rows.is_empty())
}

fn require_source_tables(conn: &Connection, from: u32) -> Result<()> {
    for table in ["issues", "dirty_issues", "export_hashes"] {
        if !named_table_exists(conn, table)? {
            return Err(BeadsError::internal(format!(
                "reviewed {from}->{} migration requires table {table}, but it is absent",
                CURRENT_SCHEMA_VERSION
            )));
        }
    }
    Ok(())
}

fn query_count(conn: &Connection, sql: &str) -> Result<u64> {
    let row = conn.query_row(sql)?;
    row.get(0)
        .and_then(SqliteValue::as_integer)
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| {
            BeadsError::internal(format!("count query returned an invalid value: {sql}"))
        })
}

fn current_runtime_shape_is_canonical(db_path: &Path) -> Result<bool> {
    reviewed_target_shape_is_canonical(db_path, current_schema_version()?)
}

/// Installed historical receipts retain their exact schema-19 target. This
/// narrowly scoped recovery check does not admit that layout to normal opens.
fn reviewed_target_shape_is_canonical(db_path: &Path, target: u32) -> Result<bool> {
    let conn = open_read_only(db_path)?;
    let canonical = query_user_version(&conn)? == target
        && if target == current_schema_version()? {
            runtime_schema_compatible(&conn)
        } else if target == 19 {
            reviewed_schema19_runtime_compatible(&conn)
        } else if target == 20 {
            reviewed_schema20_runtime_compatible(&conn)
        } else {
            false
        };
    close_connection(conn)?;
    Ok(canonical)
}

fn with_preservation_snapshot<T>(
    db_path: &Path,
    read: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let conn = open_read_only(db_path)?;
    if let Err(error) = conn.execute("BEGIN DEFERRED TRANSACTION") {
        let _ = close_connection(conn);
        return Err(BeadsError::Database(error));
    }
    let result = read(&conn);
    let rollback = conn.execute("ROLLBACK");
    let closed = close_connection(conn);
    let value = result?;
    rollback?;
    closed?;
    Ok(value)
}

fn preservation_text(value: Option<&SqliteValue>, description: &str) -> Result<String> {
    value
        .and_then(SqliteValue::as_text)
        .map(str::to_owned)
        .ok_or_else(|| {
            BeadsError::internal(format!("preservation witness has no text {description}"))
        })
}

fn capture_reviewed_state_preservation(
    db_path: &Path,
    forecast: &MigrationForecast,
) -> Result<Option<ReviewedStatePreservation>> {
    capture_reviewed_state_preservation_with_text_encoding(
        db_path,
        forecast,
        PreservationTextEncoding::ExactBytes,
    )
}

/// Historical profile digests retain their original encoding. Every live
/// source/candidate preservation comparison uses the byte-exact wrapper above.
fn capture_reviewed_state_preservation_with_text_encoding(
    db_path: &Path,
    forecast: &MigrationForecast,
    text_encoding: PreservationTextEncoding,
) -> Result<Option<ReviewedStatePreservation>> {
    let preserve_hash_bookkeeping = hash_refresh::preserves_bookkeeping(forecast)?;
    if forecast.legacy_v15_conversion.is_some() || forecast.legacy_v4_conversion.is_some() {
        // These profiles already bind their exact projected destination,
        // including raw values, rowids, sequence reservations, and schema.
        return Ok(None);
    }
    with_preservation_snapshot(db_path, |conn| {
        let mut tables = Vec::new();
        for row in
            conn.query("SELECT name FROM main.sqlite_schema WHERE type='table' ORDER BY name")?
        {
            let name = preservation_text(row.get(0), "table name")?;
            if forecast.from_version == 13
                && !preserve_hash_bookkeeping
                && matches!(name.as_str(), "dirty_issues" | "export_hashes")
            {
                // Compatibility only for already-installed old v1 receipts.
                // Fresh v13 plans require the record-preserving hash profile.
                continue;
            }
            let escaped = name.replace('\'', "''");
            let mut columns = Vec::new();
            for column in conn.query(&format!("PRAGMA main.table_xinfo('{escaped}')"))? {
                let column = preservation_text(column.get(1), "column name")?;
                if forecast.from_version != 13
                    || preserve_hash_bookkeeping
                    || name != "issues"
                    || column != "content_hash"
                {
                    columns.push(column);
                }
            }
            if columns.is_empty() {
                return Err(BeadsError::Config(format!(
                    "reviewed migration preservation refused: cannot project columns of {name}; \
                     preserve the original database and supply a reviewed migration for its shape"
                )));
            }
            let projection = reviewed_table_projection(conn, &name, &columns, &[], text_encoding)?;
            let candidate = (preserve_hash_bookkeeping && name == "issues")
                .then(|| {
                    hash_refresh::project_source_issues(
                        conn,
                        &columns,
                        forecast.prerequisites_column_added,
                    )
                })
                .transpose()?;
            tables.push(ReviewedTablePreservation {
                name,
                columns,
                projection,
                candidate,
            });
        }
        let close_metadata_column_added = tables.iter().any(|table| {
            table.name == "close_metadata"
                && !table.columns.iter().any(|column| column == "closed_by")
        });
        let mut added_empty_sequences = Vec::new();
        for (name, introduced) in [
            ("gate_result_history", 15),
            ("capacity_exemption_history", 16),
        ] {
            if forecast.from_version < introduced && !named_table_exists(conn, name)? {
                let reserved = if named_table_exists(conn, "sqlite_sequence")? {
                    query_count(
                        conn,
                        &format!("SELECT COUNT(*) FROM sqlite_sequence WHERE name='{name}'"),
                    )? > 0
                } else {
                    false
                };
                if !reserved {
                    added_empty_sequences.push(name.to_owned());
                }
            }
        }
        Ok(Some(ReviewedStatePreservation {
            application_id: query_application_id(conn)?,
            tables,
            schema: reviewed_schema_objects(conn, false, false, false)?,
            added_empty_sequences,
            close_metadata_column_added,
            gate_reporter_columns_added: forecast.gate_reporter_columns_added,
            comment_revisions_added: forecast.comment_revisions_added,
        }))
    })
}

fn reviewed_table_projection(
    conn: &Connection,
    table: &str,
    columns: &[String],
    added_empty_sequences: &[String],
    text_encoding: PreservationTextEncoding,
) -> Result<LegacyTableProjection> {
    let rowid = legacy_projection_rowid(conn, table)?;
    let escaped = table.replace('\'', "''");
    let present = conn.query(&format!("PRAGMA main.table_xinfo('{escaped}')"))?;
    for column in columns {
        if !present.iter().any(|row| {
            row.get(1)
                .and_then(SqliteValue::as_text)
                .is_some_and(|name| name.eq_ignore_ascii_case(column))
        }) {
            // SQLite's double-quoted-string compatibility can otherwise turn
            // a missing quoted column into a repeated string literal.
            return Err(BeadsError::Config(format!(
                "reviewed migration preservation refused: source column {table}.{column} is missing"
            )));
        }
    }
    let prefix = rowid.map_or_else(String::new, |alias| format!("{alias}, "));
    let selected = columns
        .iter()
        .map(|name| quote_identifier(name))
        .collect::<Vec<_>>()
        .join(", ");
    let mut rows = Vec::new();
    let mut new_sequences = Vec::new();
    for row in conn.query(&format!(
        "SELECT {prefix}{selected} FROM main.{}",
        quote_identifier(table)
    ))? {
        if table == "sqlite_sequence"
            && row
                .get(0)
                .and_then(SqliteValue::as_text)
                .is_some_and(|name| added_empty_sequences.iter().any(|added| added == name))
        {
            let name = preservation_text(row.get(0), "sequence name")?;
            if columns.len() != 2
                || columns[0] != "name"
                || columns[1] != "seq"
                || row.get(1).and_then(SqliteValue::as_integer) != Some(0)
                || new_sequences.contains(&name)
            {
                return Err(BeadsError::Config(format!(
                    "reviewed migration preservation refused: unexpected new sequence reservation for {name}"
                )));
            }
            new_sequences.push(name);
            continue;
        }
        rows.push(row.values().to_vec());
    }
    rows_projection_with_text_encoding(table, rowid.is_some(), &rows, text_encoding)
}

fn reviewed_schema_objects(
    conn: &Connection,
    project_close_metadata_addition: bool,
    project_gate_reporter_addition: bool,
    project_comment_revision_addition: bool,
) -> Result<Vec<ReviewedSchemaObjectPreservation>> {
    let mut objects = Vec::new();
    for row in conn.query(
        "SELECT type, name, tbl_name, COALESCE(sql, '') FROM main.sqlite_schema ORDER BY type, name",
    )? {
        let object_type = preservation_text(row.get(0), "schema object type")?;
        let name = preservation_text(row.get(1), "schema object name")?;
        let table = preservation_text(row.get(2), "schema object table")?;
        let sql = preservation_text(row.get(3), "schema object definition")?;
        if (object_type == "index"
            && (is_reviewed_migration_managed_index(conn, &table, &name)
                || is_reviewed_dependency_retired_index(conn, &table, &name)))
            || (matches!(table.as_str(), "issues" | "dependencies")
                && (object_type == "table" || (object_type == "index" && sql.is_empty())))
        {
            // Both source and candidate attest these exact runtime-owned
            // shapes. Only their reviewed column/key changes and canonical
            // index maintenance may differ. Exact released dependency
            // accelerators are deliberately retired by the pair-key copy;
            // same-name operator DDL is never exempted.
            continue;
        }
        let projects_close_metadata = project_close_metadata_addition
            && object_type == "table"
            && table == "close_metadata";
        let projects_gate_reporters = project_gate_reporter_addition
            && object_type == "table"
            && table == "gate_result_history";
        let projects_comment_revisions = project_comment_revision_addition
            && object_type == "table"
            && table == "comments";
        let fingerprint = if projects_close_metadata {
            legacy_close_metadata_schema_fingerprint(&sql, false)?
        } else if projects_gate_reporters {
            legacy_gate_history_schema_fingerprint(&sql, false)?
        } else if projects_comment_revisions {
            legacy_comment_revision_schema_fingerprint(&sql, false)?
        } else {
            ddl_token_fingerprint(&sql, true)
        };
        let quoted_fingerprint = if projects_close_metadata {
            legacy_close_metadata_schema_fingerprint(&sql, true)?
        } else if projects_gate_reporters {
            legacy_gate_history_schema_fingerprint(&sql, true)?
        } else if projects_comment_revisions {
            legacy_comment_revision_schema_fingerprint(&sql, true)?
        } else {
            quoted_ddl_fingerprint(&sql)
        };
        objects.push(ReviewedSchemaObjectPreservation {
            object_type,
            name,
            table,
            fingerprint,
            quoted_fingerprint,
        });
    }
    Ok(objects)
}

fn verify_reviewed_state_preservation(
    db_path: &Path,
    expected: Option<&ReviewedStatePreservation>,
    candidate: bool,
) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    with_preservation_snapshot(db_path, |conn| {
        require_preserved_application_id(conn, expected.application_id)?;
        for table in &expected.tables {
            let sequences = if candidate {
                expected.added_empty_sequences.as_slice()
            } else {
                &[]
            };
            let (columns, projection) = if candidate {
                table
                    .candidate
                    .as_ref()
                    .map_or((table.columns.as_slice(), &table.projection), |projected| {
                        (projected.columns.as_slice(), &projected.projection)
                    })
            } else {
                (table.columns.as_slice(), &table.projection)
            };
            let observed = reviewed_table_projection(
                conn,
                &table.name,
                columns,
                sequences,
                PreservationTextEncoding::ExactBytes,
            )?;
            if &observed != projection {
                return Err(BeadsError::Config(format!(
                    "reviewed migration preservation refused: table {} changed an authoritative \
                     value, row multiplicity, or hidden rowid at {}; the original database remains \
                     authoritative and the candidate will not be installed",
                    table.name,
                    db_path.display()
                )));
            }
        }
        if candidate
            && expected.gate_reporter_columns_added
            && query_count(
                conn,
                "SELECT COUNT(*) FROM gate_result_history WHERE assignee_at_report IS NOT NULL OR override_reason IS NOT NULL",
            )? != 0
        {
            return Err(BeadsError::Config(
                "reviewed migration preservation refused: historical gate assignees and overrides must remain unknown".to_owned(),
            ));
        }
        if candidate
            && expected.comment_revisions_added
            && query_count(
                conn,
                "SELECT COUNT(*) FROM comments WHERE revision IS NOT NULL",
            )? != 0
        {
            return Err(BeadsError::Config(
                "reviewed migration preservation refused: legacy comment revisions must remain unknown".to_owned(),
            ));
        }
        let observed = reviewed_schema_objects(
            conn,
            candidate && expected.close_metadata_column_added,
            candidate && expected.gate_reporter_columns_added,
            candidate && expected.comment_revisions_added,
        )?;
        for object in &expected.schema {
            if !observed.contains(object) {
                return Err(BeadsError::Config(format!(
                    "reviewed migration preservation refused: {} {} changed or disappeared at {}; \
                     preserve the original database and review that schema object before upgrading",
                    object.object_type,
                    object.name,
                    db_path.display()
                )));
            }
        }
        if !candidate && observed != expected.schema {
            return Err(BeadsError::Config(
                "reviewed migration preservation refused: the source schema changed while preparing the candidate".to_owned(),
            ));
        }
        Ok(())
    })
}

/// Reconstruct the apply-time proof for old v1 receipts as well as new ones.
/// Opening a retained family can rewrite its SHM, even through an otherwise
/// read-only engine path, so all SQLite inspection uses a verified private
/// copy. The original recovery bytes never become engine input.
fn verify_retained_migration_preservation(
    db_path: &Path,
    run_dir: &Path,
    raw_before: &RawFamilyWitness,
    forecast: &MigrationForecast,
) -> Result<()> {
    verify_retained_migration_preservation_at(db_path, run_dir, raw_before, forecast, Some(run_dir))
}

fn verify_retained_migration_preservation_at(
    db_path: &Path,
    run_dir: &Path,
    raw_before: &RawFamilyWitness,
    forecast: &MigrationForecast,
    scratch_parent: Option<&Path>,
) -> Result<()> {
    if forecast.schema19_runtime_upgrade.is_some() || forecast.schema19_preservation.is_some() {
        verify_reviewed_profile(db_path, forecast, false)?;
    }
    let before_dir = run_dir.join("before");
    verify_backup_family(db_path, &before_dir, raw_before)?;
    let mut builder = tempfile::Builder::new();
    builder.prefix("preservation-proof-");
    let private = match scratch_parent {
        Some(parent) => builder.tempdir_in(parent)?,
        None => builder.tempdir()?,
    };
    let retained_source = backup_component_path(&before_dir, db_path, "")?;
    copy_family_to_backup(&retained_source, private.path(), raw_before)?;
    verify_backup_family(&retained_source, private.path(), raw_before)?;
    let private_source = backup_component_path(private.path(), db_path, "")?;
    // Historical receipts did not record this header metadata. Reconstruct
    // its authority from the verified original family even for specialized
    // v4/v15 profiles, whose row projections cannot detect a header-only edit.
    let source_application_id = with_preservation_snapshot(&private_source, query_application_id)?;
    with_preservation_snapshot(db_path, |conn| {
        require_preserved_application_id(conn, source_application_id)
    })?;
    if forecast.from_version == 4
        || forecast.legacy_v15_conversion.is_some()
        || forecast.legacy_v4_conversion.is_some()
    {
        let verified = verify_reviewed_profile(db_path, forecast, false);
        verify_backup_family(db_path, &before_dir, raw_before)?;
        return verified;
    }
    if forecast.schema19_runtime_upgrade.is_some() || forecast.schema19_preservation.is_some() {
        verify_reviewed_profile(&private_source, forecast, true)?;
    }
    let expected = capture_reviewed_state_preservation(&private_source, forecast)?;
    let verified = verify_reviewed_state_preservation(db_path, expected.as_ref(), true);
    verify_backup_family(db_path, &before_dir, raw_before)?;
    verified
}

/// The generic v1 logical witness hashes a multiset of visible values. It
/// cannot detect changed duplicate-config precedence caused only by rowids.
/// Schema19 v2 plans also distinguish raw TEXT payloads with the same lossy
/// UTF-8 view. V3 additionally retains identifier quotation kind and bytes,
/// including lowercase double-quoted tokens that SQLite can treat as strings.
/// Historical v1/v2 digests keep their exact schema encoding; the separate
/// live source/candidate comparison always requires both fingerprints.
fn schema19_preservation_digest(
    preservation: &ReviewedStatePreservation,
    profile: &str,
) -> Result<String> {
    let mut hasher = Sha256::new();
    hash_len_prefixed(&mut hasher, profile.as_bytes());
    for table in &preservation.tables {
        if table.candidate.is_some() {
            return Err(BeadsError::internal(
                "schema19 layout upgrade cannot transform existing issue values",
            ));
        }
        hash_len_prefixed(&mut hasher, table.name.as_bytes());
        hash_len_prefixed(&mut hasher, &serde_json::to_vec(&table.columns)?);
        hash_len_prefixed(&mut hasher, &serde_json::to_vec(&table.projection)?);
    }
    for object in &preservation.schema {
        let fingerprint = if profile == SCHEMA19_PRESERVATION_PROFILE {
            &object.quoted_fingerprint
        } else {
            &object.fingerprint
        };
        for value in [
            &object.object_type,
            &object.name,
            &object.table,
            fingerprint,
        ] {
            hash_len_prefixed(&mut hasher, value.as_bytes());
        }
    }
    Ok(hex_digest(hasher.finalize().as_slice()))
}

fn validate_schema19_preservation_profile(forecast: &MigrationForecast) -> Result<()> {
    let Some(profile) = &forecast.schema19_preservation else {
        // Historical receipts retain their exact token and recovery meaning.
        // Every newly issued layout-upgrade plan supplies this profile, so an
        // old unexecuted plan cannot match a freshly recomputed apply token.
        return Ok(());
    };
    let historical = forecast.from_version == 19
        && forecast.to_version == 19
        && forecast.schema19_runtime_upgrade.is_some()
        && !forecast.gate_reporter_columns_added
        && !forecast.comment_revisions_added
        && matches!(
            profile.profile.as_str(),
            LEGACY_SCHEMA19_PRESERVATION_PROFILE
                | PREVIOUS_SCHEMA19_PRESERVATION_PROFILE
                | SCHEMA19_PRESERVATION_PROFILE
        );
    let reporter_upgrade = forecast.to_version == 20
        && forecast.schema19_runtime_upgrade.is_none()
        && forecast.gate_reporter_columns_added
        && !forecast.comment_revisions_added
        && forecast.from_version == 19
        && profile.profile == SCHEMA19_PRESERVATION_PROFILE;
    let comment_upgrade = forecast.to_version == 21
        && matches!(forecast.from_version, 19 | 20)
        && forecast.schema19_runtime_upgrade.is_none()
        && forecast.comment_revisions_added
        && forecast.gate_reporter_columns_added == (forecast.from_version == 19)
        && profile.profile == SCHEMA19_PRESERVATION_PROFILE;
    if !(historical || reporter_upgrade || comment_upgrade)
        || !recovery_pruning_hash_is_valid(&profile.source_sha256)
    {
        return Err(BeadsError::Config(
            "schema19 layout preservation profile is invalid; preserve the original database \
             and inspect the migration receipts before proceeding"
                .to_owned(),
        ));
    }
    Ok(())
}

const LEGACY_V15_PROFILE: &str = "legacy-v15-typed-dependencies-null-dirty-hashes-v1";
const LEGACY_V15_NEW_TABLES: &[&str] = &[
    "capacity_exemption_history",
    "capacity_exemptions",
    "capacity_occupancy",
    "jsonl_row_receipts",
];

fn legacy_projection_rowid(conn: &Connection, table: &str) -> Result<Option<&'static str>> {
    if table == "sqlite_sequence" {
        // A name/high-water multiset preserves sequence authority only when
        // every effective name is unique. Duplicate entries make the next
        // AUTOINCREMENT value depend on their row order, which this projection
        // deliberately omits. Match the engine's ASCII-folded TEXT cache keys
        // as well as SQLite's exact names; non-TEXT names are not cache keys.
        // This admission check changes no historical receipt hash bytes for
        // unambiguous catalogs and applies to source, candidate, and undo proofs.
        let mut names = std::collections::BTreeSet::new();
        for row in conn.query("SELECT name FROM main.sqlite_sequence")? {
            if let Some(name) = row.get(0).and_then(SqliteValue::as_text)
                && !names.insert(name.to_ascii_lowercase())
            {
                return Err(BeadsError::Config(
                    "reviewed migration preservation refused: sqlite_sequence contains duplicate \
                     sequence names; row order can change future AUTOINCREMENT values, so the \
                     rowid-free preservation proof is insufficient. Preserve the original \
                     database and recovery files; this state requires a reviewed sequence repair"
                        .to_owned(),
                ));
            }
        }
        return Ok(None);
    }
    let escaped = table.replace('\'', "''");
    let rows = conn.query(&format!("PRAGMA main.table_list('{escaped}')"))?;
    let row = rows
        .iter()
        .find(|row| row.get(1).and_then(SqliteValue::as_text) == Some(table))
        .ok_or_else(|| BeadsError::internal(format!("table_list omitted {table}")))?;
    if row.get(2).and_then(SqliteValue::as_text) != Some("table") {
        return Err(BeadsError::Config(format!(
            "reviewed migration preservation refused: {table} is not an ordinary table"
        )));
    }
    match row.get(4).and_then(SqliteValue::as_integer) {
        Some(1) => return Ok(None),
        Some(0) => {}
        _ => return Err(BeadsError::internal("table_list omitted its rowid mode")),
    }
    let columns = conn.query(&format!("PRAGMA main.table_xinfo('{escaped}')"))?;
    if columns.is_empty() {
        return Err(BeadsError::internal(format!("table_xinfo omitted {table}")));
    }
    ["rowid", "_rowid_", "oid"]
        .into_iter()
        .find(|alias| {
            !columns.iter().any(|column| {
                column
                    .get(1)
                    .and_then(SqliteValue::as_text)
                    .is_some_and(|name| name.eq_ignore_ascii_case(alias))
            })
        })
        .map(Some)
        .ok_or_else(|| {
            BeadsError::Config(format!(
                "reviewed migration preservation refused: {table} shadows every hidden rowid alias"
            ))
        })
}

#[allow(clippy::fn_params_excessive_bools)]
fn legacy_table_projection(
    conn: &Connection,
    table: &str,
    project_source: bool,
    closed_by_column_added: bool,
    gate_reporter_columns_added: bool,
    comment_revisions_added: bool,
) -> Result<LegacyTableProjection> {
    let rowid = legacy_projection_rowid(conn, table)?;
    let prefix = rowid.map_or_else(String::new, |alias| format!("{alias}, "));
    let columns = match (project_source, table) {
        (_, "sqlite_sequence") => "name, seq",
        (true, "issues") => "*, ''",
        (true, "close_metadata") if closed_by_column_added => "*, NULL",
        (true, "gate_result_history") if gate_reporter_columns_added => "*, NULL, NULL",
        (true, "comments") if comment_revisions_added => "*, NULL",
        (true, "dirty_issues") => "issue_id, marked_at",
        (true, "child_counters") => "parent_id, last_child",
        _ => "*",
    };
    let mut rows: Vec<Vec<SqliteValue>> = conn
        .query(&format!(
            "SELECT {prefix}{columns} FROM main.{}",
            quote_identifier(table)
        ))?
        .into_iter()
        .map(|row| row.values().to_vec())
        .collect();
    if project_source && table == "sqlite_sequence" {
        // The legacy declarations are non-AUTOINCREMENT, and admission
        // refuses stale sequence entries for these names. Explicit inserts
        // into the new tables establish their high-water marks, including 0
        // for an empty source. Other sequence entries must stay exact.
        for name in ["comments", "events"] {
            let maximum = conn
                .query_row(&format!("SELECT MAX(id) FROM main.{name}"))?
                .get(0)
                .and_then(SqliteValue::as_integer)
                .unwrap_or(0)
                .max(0);
            rows.push(vec![name.into(), maximum.into()]);
        }
    }
    legacy_rows_projection(table, rowid.is_some(), &rows)
}

fn legacy_rows_projection(
    table: &str,
    rowid_included: bool,
    rows: &[Vec<SqliteValue>],
) -> Result<LegacyTableProjection> {
    rows_projection_with_text_encoding(
        table,
        rowid_included,
        rows,
        PreservationTextEncoding::LegacyLossyUtf8,
    )
}

fn reviewed_rows_projection(
    table: &str,
    rowid_included: bool,
    rows: &[Vec<SqliteValue>],
) -> Result<LegacyTableProjection> {
    rows_projection_with_text_encoding(
        table,
        rowid_included,
        rows,
        PreservationTextEncoding::ExactBytes,
    )
}

fn rows_projection_with_text_encoding(
    table: &str,
    rowid_included: bool,
    rows: &[Vec<SqliteValue>],
    text_encoding: PreservationTextEncoding,
) -> Result<LegacyTableProjection> {
    let mut encoded_rows: Vec<Vec<u8>> = rows
        .iter()
        .map(|row| {
            let mut encoded = Vec::new();
            for value in row {
                match text_encoding {
                    PreservationTextEncoding::LegacyLossyUtf8 => {
                        encode_sqlite_value(&mut encoded, value);
                    }
                    PreservationTextEncoding::ExactBytes => {
                        encode_preserved_sqlite_value(&mut encoded, value);
                    }
                }
            }
            encoded
        })
        .collect();
    encoded_rows.sort();
    let mut hasher = Sha256::new();
    hash_len_prefixed(&mut hasher, table.as_bytes());
    for row in encoded_rows {
        hash_len_prefixed(&mut hasher, &row);
    }
    Ok(LegacyTableProjection {
        table: LogicalTableWitness {
            name: table.to_owned(),
            row_count: u64::try_from(rows.len())
                .map_err(|_| BeadsError::internal("projection row count does not fit u64"))?,
            rows_sha256: hex_digest(hasher.finalize().as_slice()),
        },
        rowid_included,
    })
}

/// Remove only the reviewed nullable-column addition from the candidate's
/// declaration. Every existing column, constraint, and table option remains
/// in the DDL witness, and row projection separately requires a NULL closer.
fn legacy_close_metadata_schema_fingerprint(sql: &str, preserve_quoting: bool) -> Result<String> {
    let mut tokens = ddl_tokens(sql, true, preserve_quoting);
    let closed_by_names = [
        "closed_by".to_owned(),
        quoted_identifier_token('"', "closed_by"),
        quoted_identifier_token('`', "closed_by"),
        quoted_identifier_token('[', "closed_by"),
    ];
    let mut depth = 0_usize;
    let mut addition = None;
    for (index, token) in tokens.iter().enumerate() {
        let previous = index.checked_sub(1).and_then(|index| tokens.get(index));
        if depth == 1
            && closed_by_names.contains(token)
            && previous.is_some_and(|token| matches!(token.as_str(), "(" | ","))
        {
            let delimiter = tokens.get(index + 2).map(String::as_str);
            if addition.is_some()
                || tokens.get(index + 1).map(String::as_str) != Some("text")
                || !matches!(delimiter, Some("," | ")"))
                || (previous.is_some_and(|token| token == "(") && delimiter == Some(")"))
            {
                return Err(BeadsError::internal(
                    "legacy close metadata projection requires exactly one nullable closed_by TEXT addition without defaults or constraints",
                ));
            }
            addition = Some(if previous.is_some_and(|token| token == ",") {
                index - 1..index + 2
            } else {
                index..index + 3
            });
        }
        match token.as_str() {
            "(" => depth += 1,
            ")" => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let addition = addition.ok_or_else(|| {
        BeadsError::internal("legacy close metadata projection is missing closed_by TEXT")
    })?;
    drop(tokens.drain(addition));
    Ok(tokens.join(" "))
}

/// Project only the two reviewed nullable audit additions. Historical rows
/// must separately retain NULL in both columns; no attribution is invented.
fn legacy_gate_history_schema_fingerprint(sql: &str, preserve_quoting: bool) -> Result<String> {
    nullable_columns_schema_fingerprint(
        sql,
        preserve_quoting,
        &["assignee_at_report", "override_reason"],
        "legacy gate history",
    )
}

fn legacy_comment_revision_schema_fingerprint(sql: &str, preserve_quoting: bool) -> Result<String> {
    nullable_columns_schema_fingerprint(sql, preserve_quoting, &["revision"], "comment revision")
}

fn nullable_columns_schema_fingerprint(
    sql: &str,
    preserve_quoting: bool,
    columns: &[&str],
    context: &str,
) -> Result<String> {
    let mut tokens = ddl_tokens(sql, true, preserve_quoting);
    for &column in columns {
        let names = [
            column.to_owned(),
            quoted_identifier_token('"', column),
            quoted_identifier_token('`', column),
            quoted_identifier_token('[', column),
        ];
        let mut depth = 0_usize;
        let mut addition = None;
        for (index, token) in tokens.iter().enumerate() {
            let previous = index.checked_sub(1).and_then(|index| tokens.get(index));
            if depth == 1
                && names.contains(token)
                && previous.is_some_and(|token| matches!(token.as_str(), "(" | ","))
            {
                let delimiter = tokens.get(index + 2).map(String::as_str);
                if addition.is_some()
                    || tokens.get(index + 1).map(String::as_str) != Some("text")
                    || !matches!(delimiter, Some("," | ")"))
                    || (previous.is_some_and(|token| token == "(") && delimiter == Some(")"))
                {
                    return Err(BeadsError::internal(format!(
                        "{context} projection requires exactly one nullable {column} TEXT addition without defaults or constraints"
                    )));
                }
                addition = Some(if previous.is_some_and(|token| token == ",") {
                    index - 1..index + 2
                } else {
                    index..index + 3
                });
            }
            match token.as_str() {
                "(" => depth += 1,
                ")" => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        let addition = addition.ok_or_else(|| {
            BeadsError::internal(format!("{context} projection is missing {column} TEXT"))
        })?;
        drop(tokens.drain(addition));
    }
    Ok(tokens.join(" "))
}

fn legacy_preserved_schema_witness(
    conn: &Connection,
    project_source: bool,
    closed_by_column_added: bool,
    gate_reporter_columns_added: bool,
) -> Result<String> {
    let mut hasher = Sha256::new();
    for row in conn.query(
        "SELECT type, name, tbl_name, COALESCE(sql, '') FROM main.sqlite_schema \
         ORDER BY type, name, tbl_name, COALESCE(sql, '')",
    )? {
        let object_type = row.get(0).and_then(SqliteValue::as_text).unwrap_or("");
        let name = row.get(1).and_then(SqliteValue::as_text).unwrap_or("");
        let table = row.get(2).and_then(SqliteValue::as_text).unwrap_or("");
        if matches!(
            table,
            "issues"
                | "dependencies"
                | "comments"
                | "events"
                | "dirty_issues"
                | "export_hashes"
                | "child_counters"
        ) || LEGACY_V15_NEW_TABLES.contains(&table)
            || REVIEWED_LEGACY_V15_RETIRED_INDEXES.contains(&name)
            || (object_type == "index" && is_reviewed_migration_managed_index(conn, table, name))
        {
            // Managed index definitions are independently checked by source
            // admission and candidate runtime attestation. Their recreation
            // may add IF NOT EXISTS or unquote canonical column names.
            continue;
        }
        for value in row.values().iter().take(3) {
            hash_sqlite_value(&mut hasher, value);
        }
        let sql = row.get(3).and_then(SqliteValue::as_text).unwrap_or("");
        // Retain grouping for this newly admitted conversion. A rewrite that
        // changes operator CHECK/partial-index parentheses must be refused,
        // even when its present rows happen to satisfy both expressions.
        let fingerprint = if closed_by_column_added
            && !project_source
            && object_type == "table"
            && table == "close_metadata"
        {
            legacy_close_metadata_schema_fingerprint(sql, false)?
        } else if gate_reporter_columns_added
            && !project_source
            && object_type == "table"
            && table == "gate_result_history"
        {
            legacy_gate_history_schema_fingerprint(sql, false)?
        } else {
            ddl_token_fingerprint(sql, true)
        };
        hash_len_prefixed(&mut hasher, fingerprint.as_bytes());
    }
    Ok(hex_digest(hasher.finalize().as_slice()))
}

#[allow(clippy::fn_params_excessive_bools)]
fn legacy_v15_projection(
    conn: &Connection,
    project_source: bool,
    closed_by_column_added: bool,
    gate_reporter_columns_added: bool,
    comment_revisions_added: bool,
) -> Result<LegacyV15Projection> {
    if !project_source {
        for row in conn.query("SELECT name FROM main.sqlite_schema WHERE type='index'")? {
            if let Some(name) = row.get(0).and_then(SqliteValue::as_text)
                && REVIEWED_LEGACY_V15_RETIRED_INDEXES.contains(&name)
            {
                return Err(BeadsError::Config(format!(
                    "legacy v15 conversion left retired index {name} in the destination"
                )));
            }
        }
    }
    let mut tables = Vec::new();
    for row in conn.query("SELECT name FROM main.sqlite_schema WHERE type='table' ORDER BY name")? {
        let name = row
            .get(0)
            .and_then(SqliteValue::as_text)
            .ok_or_else(|| BeadsError::internal("projection table name is not text"))?;
        tables.push(legacy_table_projection(
            conn,
            name,
            project_source,
            closed_by_column_added,
            gate_reporter_columns_added,
            comment_revisions_added,
        )?);
    }
    if project_source {
        for name in LEGACY_V15_NEW_TABLES {
            tables.push(legacy_rows_projection(name, true, &[])?);
        }
    }
    tables.sort_by(|left, right| left.table.name.cmp(&right.table.name));
    Ok(LegacyV15Projection {
        profile: LEGACY_V15_PROFILE.to_owned(),
        closed_by_column_added,
        gate_reporter_columns_added,
        comment_revisions_added,
        tables,
        preserved_schema_sha256: legacy_preserved_schema_witness(
            conn,
            project_source,
            closed_by_column_added,
            gate_reporter_columns_added,
        )?,
        retired_indexes: REVIEWED_LEGACY_V15_RETIRED_INDEXES
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
    })
}

fn verify_legacy_v15_projection(
    db_path: &Path,
    expected: Option<&LegacyV15Projection>,
    project_source: bool,
) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let conn = open_read_only(db_path)?;
    let observed = legacy_v15_projection(
        &conn,
        project_source,
        expected.closed_by_column_added,
        expected.gate_reporter_columns_added,
        expected.comment_revisions_added,
    );
    let closed = close_connection(conn);
    let observed = observed?;
    closed?;
    if &observed != expected {
        return Err(BeadsError::internal(format!(
            "legacy v15 conversion projection mismatch at {}; refusing to install or \
             overwrite this database (expected={expected:?}, observed={observed:?})",
            db_path.display()
        )));
    }
    Ok(())
}

fn verify_reviewed_profile(
    db_path: &Path,
    forecast: &MigrationForecast,
    project_source: bool,
) -> Result<()> {
    validate_schema19_preservation_profile(forecast)?;
    if let Some(expected) = forecast.application_id {
        with_preservation_snapshot(db_path, |conn| {
            require_preserved_application_id(conn, expected)
        })?;
    }
    if let Some(upgrade) = forecast.schema19_runtime_upgrade {
        if forecast.from_version != 19
            || forecast.to_version != 19
            || forecast.legacy_v4_conversion.is_some()
            || forecast.legacy_v15_conversion.is_some()
            || forecast.content_hash_refresh_profile.is_some()
            || forecast.content_hash_rows_rebuilt != 0
            || forecast.gate_result_history_created
            || forecast.gate_reporter_columns_added
            || forecast.comment_revisions_added
            || forecast.prerequisites_column_added
            || forecast.dependency_type_key_added
            || !forecast.post_migration_maintenance
            || !(upgrade.jsonl_row_receipts_created || upgrade.closed_by_column_added)
        {
            return Err(BeadsError::Config(
                "schema-19 runtime upgrade requires its exclusive reviewed additive profile"
                    .to_owned(),
            ));
        }
        with_preservation_snapshot(db_path, |conn| {
            if project_source {
                if reviewed_runtime_schema_upgrade(conn)? != Some(upgrade) {
                    return Err(BeadsError::Config(
                        "schema-19 source layout differs from the reviewed upgrade forecast"
                            .to_owned(),
                    ));
                }
            } else if !reviewed_schema19_runtime_compatible(conn)
                || (upgrade.jsonl_row_receipts_created
                    && query_count(conn, "SELECT COUNT(*) FROM jsonl_row_receipts")? != 0)
                || (upgrade.closed_by_column_added
                    && query_count(
                        conn,
                        "SELECT COUNT(*) FROM close_metadata WHERE closed_by IS NOT NULL",
                    )? != 0)
            {
                return Err(BeadsError::Config(
                    "schema-19 candidate does not match the reviewed additive layout; new \
                     receipts must be empty and historical close actors must remain unknown"
                        .to_owned(),
                ));
            }
            Ok(())
        })?;
    }
    if project_source && let Some(profile) = &forecast.schema19_preservation {
        let text_encoding = match profile.profile.as_str() {
            LEGACY_SCHEMA19_PRESERVATION_PROFILE => PreservationTextEncoding::LegacyLossyUtf8,
            PREVIOUS_SCHEMA19_PRESERVATION_PROFILE | SCHEMA19_PRESERVATION_PROFILE => {
                PreservationTextEncoding::ExactBytes
            }
            _ => {
                return Err(BeadsError::internal(
                    "unvalidated schema19 preservation profile",
                ));
            }
        };
        let preservation = capture_reviewed_state_preservation_with_text_encoding(
            db_path,
            forecast,
            text_encoding,
        )?
        .ok_or_else(|| BeadsError::internal("schema19 source preservation witness is absent"))?;
        if schema19_preservation_digest(&preservation, &profile.profile)? != profile.source_sha256 {
            return Err(BeadsError::Config(
                    "schema19 source preservation witness changed: authoritative values, rowids, \
                     sequences, or schema differ from the reviewed plan; preserve the original and re-plan"
                        .to_owned(),
                ));
        }
    }
    if (forecast.from_version == 4) != forecast.legacy_v4_conversion.is_some()
        || (forecast.legacy_v4_conversion.is_some() && forecast.legacy_v15_conversion.is_some())
    {
        return Err(BeadsError::Config(
            "reviewed schema4 migration requires its complete, exclusive destination projection"
                .to_owned(),
        ));
    }
    if let Some(expected) = &forecast.legacy_v4_conversion {
        legacy_v4::verify(db_path, expected, project_source, forecast.to_version)?;
    }
    verify_legacy_v15_projection(
        db_path,
        forecast.legacy_v15_conversion.as_ref(),
        project_source,
    )
}

fn logical_witness(db_path: &Path) -> Result<LogicalDatabaseWitness> {
    let conn = open_read_only(db_path)?;
    // FrankenSQLite's integrity walker intentionally switches to the
    // transaction's live freelist projection while an explicit transaction is
    // active.  A read-only DEFERRED transaction can therefore report a false
    // orphan for a healthy file whose committed freelist is non-empty.  Keep
    // the schema/content reads in one stable snapshot, but attest integrity on
    // both sides of that snapshot from autocommit state.  The caller already
    // holds the database-family write authority for the whole operation.
    let integrity_before = match integrity_check_messages(&conn) {
        Ok(messages) => messages.join("\n"),
        Err(error) => {
            let _ = close_connection(conn);
            return Err(error);
        }
    };
    if let Err(error) = conn.execute("BEGIN DEFERRED TRANSACTION") {
        let _ = close_connection(conn);
        return Err(BeadsError::Database(error));
    }
    let result = logical_witness_from_connection(&conn, integrity_before.clone());
    let transaction_result = conn
        .execute("ROLLBACK")
        .map(|_| ())
        .map_err(BeadsError::Database);
    let integrity_after = if transaction_result.is_ok() {
        integrity_check_messages(&conn).map(|messages| messages.join("\n"))
    } else {
        Ok(String::new())
    };
    let close_result = close_connection(conn);
    let mut witness = result?;
    transaction_result?;
    let integrity_after = integrity_after?;
    close_result?;
    if integrity_before != integrity_after {
        return Err(BeadsError::internal(format!(
            "database integrity changed while capturing the migration witness \
             (before={integrity_before:?}, after={integrity_after:?})"
        )));
    }
    witness.integrity_check = integrity_after;
    Ok(witness)
}

fn logical_witness_from_connection(
    conn: &Connection,
    integrity_check: String,
) -> Result<LogicalDatabaseWitness> {
    let user_version = query_user_version(conn)?;

    let schema_rows = conn.query(
        "SELECT type, name, tbl_name, COALESCE(sql, '') \
         FROM sqlite_master \
         ORDER BY type, name, tbl_name, COALESCE(sql, '')",
    )?;
    let mut schema_hasher = Sha256::new();
    for row in &schema_rows {
        for index in 0..3 {
            hash_sqlite_value(
                &mut schema_hasher,
                row.get(index).unwrap_or(&SqliteValue::Null),
            );
        }
        let ddl = row.get(3).and_then(SqliteValue::as_text).unwrap_or("");
        hash_len_prefixed(
            &mut schema_hasher,
            ddl_token_fingerprint(ddl, false).as_bytes(),
        );
    }
    let schema_sha256 = hex_digest(schema_hasher.finalize().as_slice());

    let table_rows = conn.query(
        "SELECT name FROM sqlite_master \
         WHERE type='table' \
         ORDER BY name",
    )?;
    let mut tables = Vec::with_capacity(table_rows.len());
    let mut contents_hasher = Sha256::new();
    for table_row in table_rows {
        let name = table_row
            .get(0)
            .and_then(SqliteValue::as_text)
            .ok_or_else(|| BeadsError::internal("sqlite_master table name was not text"))?
            .to_string();
        let quoted = quote_identifier(&name);
        let columns = conn.query(&format!("PRAGMA table_info({quoted})"))?.len();
        let rows = conn.query(&format!("SELECT * FROM {quoted}"))?;
        let mut encoded_rows = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut encoded = Vec::new();
            for index in 0..columns {
                encode_sqlite_value(&mut encoded, row.get(index).unwrap_or(&SqliteValue::Null));
            }
            encoded_rows.push(encoded);
        }
        encoded_rows.sort();
        let mut table_hasher = Sha256::new();
        hash_len_prefixed(&mut table_hasher, name.as_bytes());
        for encoded in &encoded_rows {
            hash_len_prefixed(&mut table_hasher, encoded);
            hash_len_prefixed(&mut contents_hasher, name.as_bytes());
            hash_len_prefixed(&mut contents_hasher, encoded);
        }
        tables.push(LogicalTableWitness {
            name,
            row_count: u64::try_from(encoded_rows.len()).map_err(|_| {
                BeadsError::internal("logical witness row count does not fit in u64")
            })?,
            rows_sha256: hex_digest(table_hasher.finalize().as_slice()),
        });
    }

    Ok(LogicalDatabaseWitness {
        user_version,
        integrity_check,
        schema_sha256,
        contents_sha256: hex_digest(contents_hasher.finalize().as_slice()),
        tables,
    })
}

fn integrity_check_messages(conn: &Connection) -> Result<Vec<String>> {
    let rows = conn.query("PRAGMA integrity_check")?;
    let mut messages = Vec::new();
    for row in rows {
        for value in row.values() {
            if let Some(text) = value.as_text() {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    messages.push(trimmed.to_string());
                }
            }
        }
    }
    if messages.is_empty() {
        messages.push("integrity_check returned no diagnostic rows".to_string());
    }
    Ok(messages)
}

fn integrity_check_is_clean(integrity_check: &str) -> bool {
    integrity_check.trim().eq_ignore_ascii_case("ok")
}

/// Decide whether recovery may continue past a recovered private copy
/// (`probe_db`, witnessed as `expected`) whose integrity check failed.
///
/// Recovery rebuilds only the derived index, and the probe's main/WAL/journal
/// bytes were just proven unchanged, so the damage was already in the durable
/// family. When rebuilding the user indexes on a further private copy clears
/// it without changing the schema or any row, it is the damage
/// `br doctor --repair-indexes` fixes, and refusing engine admission would only
/// lock the operator out of that command (GH #523). Anything else refuses.
fn admit_preexisting_index_damage(
    probe_db: &Path,
    rehearsal_dir: &Path,
    expected: &LogicalDatabaseWitness,
    policy: PreexistingIndexCorruption,
) -> Result<IndexCorruptionFinding> {
    let summary = integrity_summary(&expected.integrity_check);
    if !index_rebuild_restores_integrity(probe_db, rehearsal_dir, expected)? {
        return Err(BeadsError::internal(format!(
            "private engine recovery did not produce clean integrity ({summary}), and \
             rebuilding every index on a private copy did not repair it, so the damage is not \
             confined to indexes. The live database was not touched; run `br doctor` for \
             diagnosis"
        )));
    }
    let finding = IndexCorruptionFinding {
        integrity_check: expected.integrity_check.clone(),
        remediation: IndexCorruptionFinding::REMEDIATION,
        index_entries_without_table_rows: integrity_reports_index_entries_without_table_rows(
            &expected.integrity_check,
        ),
    };
    match policy {
        PreexistingIndexCorruption::Refuse => {
            let warning = if finding.index_entries_without_table_rows {
                format!(" {}", IndexCorruptionFinding::MISSING_ROWS_WARNING)
            } else {
                String::new()
            };
            Err(BeadsError::internal(format!(
                "private engine recovery did not produce clean integrity because the database \
                 already has corrupt indexes ({summary}). A private rehearsal showed that \
                 rebuilding them repairs it without changing any row. The live database was not \
                 touched. Run `br doctor migrate-schema recover` to restore the WAL index, then \
                 `{}` to rebuild the indexes.{warning}",
                IndexCorruptionFinding::REMEDIATION
            )))
        }
        PreexistingIndexCorruption::Admit => Ok(finding),
    }
}

/// The first few diagnostics of an integrity report on one line.
fn integrity_summary(integrity_check: &str) -> String {
    const SHOWN: usize = 3;
    let messages = integrity_check
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("*** in database"))
        .collect::<Vec<_>>();
    let mut summary = messages
        .iter()
        .take(SHOWN)
        .copied()
        .collect::<Vec<_>>()
        .join("; ");
    if messages.len() > SHOWN {
        summary = format!("{summary}; and {} more", messages.len() - SHOWN);
    }
    summary
}

/// Rehearse `br doctor --repair-indexes` on a private copy of `db_path`'s
/// family made in the new directory `rehearsal_dir`: rebuild every user
/// index, then require clean integrity with the schema and every row
/// unchanged from `before`. `false` means the damage is not confined to
/// what that command repairs (GH #523). Only the private copy is written.
fn index_rebuild_restores_integrity(
    db_path: &Path,
    rehearsal_dir: &Path,
    before: &LogicalDatabaseWitness,
) -> Result<bool> {
    ensure_new_directory(rehearsal_dir)?;
    let family = recovery_family_witness(db_path)?;
    copy_family_to_backup(db_path, rehearsal_dir, &family)?;
    verify_backup_family(db_path, rehearsal_dir, &family)?;
    let copy = backup_component_path(rehearsal_dir, db_path, "")?;
    let conn = Connection::open(copy.to_string_lossy().into_owned())?;
    let rebuilt = (|| -> Result<()> {
        let names = conn
            .query(
                "SELECT name FROM sqlite_master WHERE type = 'index' \
                 AND name NOT LIKE 'sqlite_autoindex_%' AND sql IS NOT NULL ORDER BY name",
            )?
            .iter()
            .filter_map(|row| row.get(0).and_then(SqliteValue::as_text).map(String::from))
            .collect::<Vec<_>>();
        conn.execute("BEGIN IMMEDIATE")?;
        for name in &names {
            if let Err(error) = conn.execute(&format!("REINDEX {}", quote_identifier(name))) {
                let _ = conn.execute("ROLLBACK");
                return Err(error.into());
            }
        }
        conn.execute("COMMIT")?;
        Ok(())
    })();
    let closed = close_connection(conn);
    let after = rebuilt.and(closed).and_then(|()| logical_witness(&copy));
    match after {
        Ok(after) => Ok(integrity_check_is_clean(&after.integrity_check)
            && logical_witnesses_match_except_integrity(before, &after)),
        Err(error) => {
            tracing::warn!(
                %error,
                copy = %copy.display(),
                "rebuilding indexes on a private recovery copy failed"
            );
            Ok(false)
        }
    }
}

fn integrity_check_is_repairable(integrity_check: &str) -> bool {
    let mut saw_repairable = false;
    for message in integrity_check
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let lower = message.to_ascii_lowercase();
        if lower.contains("never used")
            || lower.contains("missing from index")
            || lower.contains("out of order")
        {
            saw_repairable = true;
            continue;
        }
        if lower.contains("*** in database") {
            continue;
        }
        return false;
    }
    saw_repairable
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Historical DDL fingerprint, originally normalized to tolerate engine
/// rebuilds that reserialized `sqlite_master` text (beads_rust-891u). This
/// removes comments, whitespace, parentheses, identifier quotes, and case
/// outside string literals. Preserve its encoding for existing receipts:
/// grouping and quoting can change semantics, so new preservation proofs
/// additionally require [`quoted_ddl_fingerprint`].
fn ddl_token_fingerprint(sql: &str, preserve_grouping: bool) -> String {
    ddl_tokens(sql, preserve_grouping, false).join(" ")
}

/// A conservative schema witness: keep grouping, quotation delimiters and
/// exact quoted bytes. SQLite can interpret `"missing"` as a string when it
/// cannot resolve that name; bare, backtick and bracket spellings do not have
/// that fallback. No identifier resolution or DDL rewriting belongs here.
fn quoted_ddl_fingerprint(sql: &str) -> String {
    ddl_tokens(sql, true, true).join(" ")
}

fn quoted_identifier_token(delimiter: char, identifier: &str) -> String {
    format!("quoted:{delimiter}:{}", hex_digest(identifier.as_bytes()))
}

fn ddl_tokens(sql: &str, preserve_grouping: bool, preserve_quoting: bool) -> Vec<String> {
    fn flush(word: &mut String, tokens: &mut Vec<String>) {
        if !word.is_empty() {
            tokens.push(word.to_ascii_lowercase());
            word.clear();
        }
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '-' if chars.peek() == Some(&'-') => {
                flush(&mut word, &mut tokens);
                for next in chars.by_ref() {
                    if next == '\n' {
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                flush(&mut word, &mut tokens);
                chars.next();
                let mut previous = '\0';
                for next in chars.by_ref() {
                    if previous == '*' && next == '/' {
                        break;
                    }
                    previous = next;
                }
            }
            '\'' => {
                flush(&mut word, &mut tokens);
                let mut literal = String::from("'");
                loop {
                    match chars.next() {
                        Some('\'') if chars.peek() == Some(&'\'') => {
                            literal.push_str("''");
                            chars.next();
                        }
                        Some('\'') | None => {
                            literal.push('\'');
                            break;
                        }
                        Some(inner) => literal.push(inner),
                    }
                }
                tokens.push(literal);
            }
            '"' | '`' | '[' if preserve_grouping => {
                flush(&mut word, &mut tokens);
                let closing = if c == '[' { ']' } else { c };
                let mut identifier = String::new();
                while let Some(inner) = chars.next() {
                    if inner == closing {
                        if chars.peek() == Some(&closing) {
                            identifier.push(inner);
                            chars.next();
                        } else {
                            break;
                        }
                    } else {
                        identifier.push(inner);
                    }
                }
                // Preserve the old classifier only for historical profile
                // digests. Every live comparison retains quotation kind even
                // for ordinary lowercase names, because DQS string fallback
                // makes a bare spelling semantically different.
                if preserve_quoting {
                    tokens.push(quoted_identifier_token(c, &identifier));
                } else if fsqlite_ast::quote_ident_if_needed(&identifier) == identifier {
                    tokens.push(identifier);
                } else {
                    tokens.push(format!("quoted:{}", hex_digest(identifier.as_bytes())));
                }
            }
            '(' | ')' if preserve_grouping => {
                flush(&mut word, &mut tokens);
                tokens.push(c.to_string());
            }
            c if c.is_whitespace() || matches!(c, '"' | '`' | '[' | ']' | '(' | ')' | ';') => {
                flush(&mut word, &mut tokens);
            }
            c if c.is_alphanumeric() || matches!(c, '_' | '$' | '.') => word.push(c),
            other => {
                flush(&mut word, &mut tokens);
                tokens.push(other.to_string());
            }
        }
    }
    flush(&mut word, &mut tokens);
    tokens
}

fn hash_sqlite_value(hasher: &mut Sha256, value: &SqliteValue) {
    let mut encoded = Vec::new();
    encode_sqlite_value(&mut encoded, value);
    hash_len_prefixed(hasher, &encoded);
}

/// Preserve TEXT storage bytes without changing historical v1 logical/legacy
/// receipt encodings. `SmallText`'s `as_bytes()` dereferences its lossy `str`
/// view, so distinct invalid UTF-8 payloads would otherwise share a witness.
fn encode_preserved_sqlite_value(output: &mut Vec<u8>, value: &SqliteValue) {
    if let SqliteValue::Text(text) = value {
        output.push(3);
        append_len_prefixed(output, text.as_bytes_direct());
    } else {
        encode_sqlite_value(output, value);
    }
}

fn encode_sqlite_value(output: &mut Vec<u8>, value: &SqliteValue) {
    match value {
        SqliteValue::Null => output.push(0),
        SqliteValue::Integer(value) => {
            output.push(1);
            output.extend_from_slice(&value.to_le_bytes());
        }
        SqliteValue::Float(value) => {
            output.push(2);
            output.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        SqliteValue::Text(value) => {
            output.push(3);
            append_len_prefixed(output, value.as_bytes());
        }
        SqliteValue::Blob(value) => {
            output.push(4);
            append_len_prefixed(output, value.as_ref());
        }
    }
}

fn append_len_prefixed(output: &mut Vec<u8>, bytes: &[u8]) {
    output.extend_from_slice(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
    output.extend_from_slice(bytes);
}

fn hash_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
    hasher.update(bytes);
}

fn raw_family_witness(db_path: &Path) -> Result<RawFamilyWitness> {
    raw_family_witness_for_suffixes(db_path, FAMILY_SUFFIXES.iter().copied())
}

fn raw_family_witness_for_suffixes<'a>(
    db_path: &Path,
    suffixes: impl Iterator<Item = &'a str>,
) -> Result<RawFamilyWitness> {
    let mut components = Vec::with_capacity(FAMILY_SUFFIXES.len());
    for suffix in suffixes {
        let path = family_component_path(db_path, suffix);
        match secure_file_metadata(&path)? {
            Some(metadata) => {
                let (length, sha256) = hash_regular_file(&path, &metadata)?;
                components.push(RawComponentWitness {
                    suffix: suffix.to_string(),
                    present: true,
                    length: Some(length),
                    sha256: Some(sha256),
                    unix_mode: unix_file_mode(&metadata),
                });
            }
            None => components.push(RawComponentWitness {
                suffix: suffix.to_string(),
                present: false,
                length: None,
                sha256: None,
                unix_mode: None,
            }),
        }
    }
    Ok(RawFamilyWitness { components })
}

fn family_component_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut value = OsString::from(db_path.as_os_str());
    value.push(suffix);
    PathBuf::from(value)
}

fn backup_component_path(before_dir: &Path, db_path: &Path, suffix: &str) -> Result<PathBuf> {
    let file_name = db_path.file_name().ok_or_else(|| {
        BeadsError::internal(format!(
            "database path has no file name: {}",
            db_path.display()
        ))
    })?;
    let mut backup_name = OsString::from(file_name);
    backup_name.push(suffix);
    Ok(before_dir.join(backup_name))
}

fn secure_file_metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(BeadsError::internal(format!(
                    "refusing schema migration file-family symlink {}",
                    path.display()
                )));
            }
            if !metadata.is_file() {
                return Err(BeadsError::internal(format!(
                    "schema migration family member is not a regular file: {}",
                    path.display()
                )));
            }
            Ok(Some(metadata))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(BeadsError::Io(error)),
    }
}

fn refuse_non_regular_component(db_path: &Path) -> Result<()> {
    if secure_file_metadata(db_path)?.is_none() {
        return Err(BeadsError::DatabaseNotFound {
            path: db_path.to_path_buf(),
        });
    }
    for suffix in &FAMILY_SUFFIXES[1..] {
        let _ = secure_file_metadata(&family_component_path(db_path, suffix))?;
    }
    Ok(())
}

fn hash_regular_file(path: &Path, expected: &fs::Metadata) -> Result<(u64, String)> {
    let mut file = File::open(path).map_err(BeadsError::Io)?;
    let opened = file.metadata().map_err(BeadsError::Io)?;
    if !same_file_identity(expected, &opened) {
        return Err(BeadsError::internal(format!(
            "schema migration file changed identity while opening {}",
            path.display()
        )));
    }
    let mut hasher = Sha256::new();
    let mut length = 0_u64;
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(BeadsError::Io)?;
        if read == 0 {
            break;
        }
        length = length
            .checked_add(u64::try_from(read).unwrap_or(u64::MAX))
            .ok_or_else(|| BeadsError::internal("schema migration file length overflow"))?;
        hasher.update(&buffer[..read]);
    }
    Ok((length, hex_digest(hasher.finalize().as_slice())))
}

#[cfg(unix)]
fn same_file_identity(expected: &fs::Metadata, opened: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    expected.dev() == opened.dev()
        && expected.ino() == opened.ino()
        && expected.len() == opened.len()
}

#[cfg(not(unix))]
fn same_file_identity(expected: &fs::Metadata, opened: &fs::Metadata) -> bool {
    expected.len() == opened.len()
}

// The `Option` is required by the shared signature: the `#[cfg(not(unix))]`
// twin below returns `None`.
#[cfg(unix)]
#[allow(clippy::unnecessary_wraps)]
fn unix_file_mode(metadata: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(metadata.permissions().mode())
}

#[cfg(not(unix))]
fn unix_file_mode(_metadata: &fs::Metadata) -> Option<u32> {
    None
}

fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn compute_plan_token(
    database_path: &str,
    logical: &LogicalDatabaseWitness,
    forecast: &MigrationForecast,
) -> Result<String> {
    let material = PlanTokenMaterial {
        contract: PLAN_SCHEMA,
        database_path,
        from_version: forecast.from_version,
        to_version: forecast.to_version,
        logical_witness: logical,
        forecast,
    };
    let encoded = serde_json::to_vec(&material).map_err(BeadsError::Json)?;
    Ok(hex_digest(Sha256::digest(encoded).as_slice()))
}

fn constant_time_text_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut difference = left.len() ^ right.len();
    let length = left.len().max(right.len());
    for index in 0..length {
        let left_byte = left.get(index).copied().unwrap_or(0);
        let right_byte = right.get(index).copied().unwrap_or(0);
        difference |= usize::from(left_byte ^ right_byte);
    }
    difference == 0
}

fn migration_runs_root(beads_dir: &Path) -> PathBuf {
    beads_dir.join(".br_recovery").join("schema-migrations")
}

fn allocate_run_id(beads_dir: &Path) -> Result<String> {
    let recovery_root = beads_dir.join(".br_recovery");
    ensure_directory(&recovery_root)?;
    set_private_directory_permissions(&recovery_root)?;
    let root = migration_runs_root(beads_dir);
    ensure_directory(&root)?;
    set_private_directory_permissions(&root)?;
    for counter in 0_u32..1000 {
        let run_id = format!(
            "{}-{}-{counter}",
            Utc::now().format("%Y%m%dT%H%M%S%.6fZ"),
            std::process::id()
        );
        let candidate = root.join(&run_id);
        match fs::create_dir(&candidate) {
            Ok(()) => {
                set_private_directory_permissions(&candidate)?;
                sync_directory(&root)?;
                return Ok(run_id);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(BeadsError::Io(error)),
        }
    }
    Err(BeadsError::internal(
        "could not allocate a unique schema-migration run id",
    ))
}

fn ensure_directory(path: &Path) -> Result<()> {
    if path.exists() {
        let metadata = fs::symlink_metadata(path).map_err(BeadsError::Io)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(BeadsError::internal(format!(
                "schema migration artifact path is not a real directory: {}",
                path.display()
            )));
        }
        return Ok(());
    }
    let parent = path.parent().ok_or_else(|| {
        BeadsError::internal(format!(
            "schema migration artifact directory has no parent: {}",
            path.display()
        ))
    })?;
    ensure_directory(parent)?;
    match fs::create_dir(path) {
        Ok(()) => {
            set_private_directory_permissions(path)?;
            sync_directory(parent)?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path).map_err(BeadsError::Io)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                Err(BeadsError::internal(format!(
                    "schema migration artifact path raced to a non-directory: {}",
                    path.display()
                )))
            } else {
                Ok(())
            }
        }
        Err(error) => Err(BeadsError::Io(error)),
    }
}

fn ensure_new_directory(path: &Path) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        BeadsError::internal(format!(
            "schema migration directory has no parent: {}",
            path.display()
        ))
    })?;
    ensure_directory(parent)?;
    fs::create_dir(path).map_err(BeadsError::Io)?;
    set_private_directory_permissions(path)?;
    sync_directory(parent)
}

fn copy_family_to_backup(
    db_path: &Path,
    before_dir: &Path,
    expected: &RawFamilyWitness,
) -> Result<()> {
    for component in &expected.components {
        if !component.present {
            continue;
        }
        let source = family_component_path(db_path, &component.suffix);
        let destination = backup_component_path(before_dir, db_path, &component.suffix)?;
        copy_regular_file_new(&source, &destination, None)?;
    }
    sync_directory(before_dir)
}

fn copy_regular_file_new(
    source: &Path,
    destination: &Path,
    restored_unix_mode: Option<u32>,
) -> Result<()> {
    let source_metadata = secure_file_metadata(source)?.ok_or_else(|| {
        BeadsError::internal(format!(
            "schema migration source disappeared before copy: {}",
            source.display()
        ))
    })?;
    let mut source_file = File::open(source).map_err(BeadsError::Io)?;
    let opened_metadata = source_file.metadata().map_err(BeadsError::Io)?;
    if !same_file_identity(&source_metadata, &opened_metadata) {
        return Err(BeadsError::internal(format!(
            "schema migration source changed identity before copy: {}",
            source.display()
        )));
    }
    let mut destination_file = open_private_file_new(destination)?;
    std::io::copy(&mut source_file, &mut destination_file).map_err(BeadsError::Io)?;
    destination_file.sync_all().map_err(BeadsError::Io)?;
    set_file_permissions(destination, restored_unix_mode)?;
    Ok(())
}

/// Publish only a complete, receipt-verified restore component. A failed or
/// interrupted copy must not leave a partial main/WAL at its final name: the
/// undo and pre-install recovery protocols correctly refuse unknown live
/// bytes, so such a file would prevent their next invocation from resuming.
/// Staging evidence remains at a unique private name on failure, and an
/// existing destination is never replaced.
fn copy_verified_restore_component_new(
    source: &Path,
    destination: &Path,
    expected: &RawComponentWitness,
) -> Result<()> {
    copy_verified_restore_component_with_copy(source, destination, expected, std::io::copy)
}

fn copy_verified_restore_component_with_copy(
    source: &Path,
    destination: &Path,
    expected: &RawComponentWitness,
    copy: impl FnOnce(&mut File, &mut File) -> std::io::Result<u64>,
) -> Result<()> {
    let source_metadata = secure_file_metadata(source)?.ok_or_else(|| {
        BeadsError::internal(format!(
            "schema migration restore source disappeared before copy: {}",
            source.display()
        ))
    })?;
    let mut source_file = File::open(source).map_err(BeadsError::Io)?;
    if !same_file_identity(&source_metadata, &source_file.metadata()?) {
        return Err(BeadsError::internal(format!(
            "schema migration restore source changed identity before copy: {}",
            source.display()
        )));
    }
    let (staged_path, mut staged_file) = allocate_staged_migration_file(destination, "restore")?;
    copy(&mut source_file, &mut staged_file).map_err(BeadsError::Io)?;
    verify_component_bytes(&staged_path, &staged_file.metadata()?, expected)?;
    set_file_permissions(&staged_path, expected.unix_mode)?;
    // Keep the writable handle through chmod and fsync, including when the
    // recorded mode is read-only. Publication cannot expose incomplete bytes
    // or a mode change that has not passed its durability barrier.
    staged_file.sync_all().map_err(BeadsError::Io)?;
    drop(staged_file);
    rename_path_no_replace(&staged_path, destination)?;
    sync_directory(destination.parent().ok_or_else(|| {
        BeadsError::internal("schema migration restore destination has no parent")
    })?)
}

fn verify_backup_family(
    db_path: &Path,
    before_dir: &Path,
    expected: &RawFamilyWitness,
) -> Result<()> {
    for component in &expected.components {
        let backup = backup_component_path(before_dir, db_path, &component.suffix)?;
        let metadata = secure_file_metadata(&backup)?;
        if !component.present {
            if metadata.is_some() {
                return Err(BeadsError::internal(format!(
                    "unexpected backup exists for absent family member {}",
                    backup.display()
                )));
            }
            continue;
        }
        let metadata = metadata.ok_or_else(|| {
            BeadsError::internal(format!(
                "required schema migration backup is missing: {}",
                backup.display()
            ))
        })?;
        let (length, sha256) = hash_regular_file(&backup, &metadata)?;
        if component.length != Some(length) || component.sha256.as_deref() != Some(&sha256) {
            return Err(BeadsError::internal(format!(
                "schema migration backup hash mismatch for {}",
                backup.display()
            )));
        }
    }
    Ok(())
}

fn write_json_new<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let encoded = serde_json::to_vec_pretty(value).map_err(BeadsError::Json)?;
    let parent = path.parent().ok_or_else(|| {
        BeadsError::internal(format!(
            "schema migration receipt path has no parent: {}",
            path.display()
        ))
    })?;
    let (staged_path, mut file) = allocate_staged_migration_file(path, "write")?;
    file.write_all(&encoded).map_err(BeadsError::Io)?;
    file.write_all(b"\n").map_err(BeadsError::Io)?;
    file.sync_all().map_err(BeadsError::Io)?;
    drop(file);
    rename_path_no_replace(&staged_path, path)?;
    sync_directory(parent)?;
    Ok(())
}

fn allocate_staged_migration_file(path: &Path, operation: &str) -> Result<(PathBuf, File)> {
    let parent = path.parent().ok_or_else(|| {
        BeadsError::internal(format!(
            "schema migration artifact path has no parent: {}",
            path.display()
        ))
    })?;
    let file_name = path.file_name().ok_or_else(|| {
        BeadsError::internal(format!(
            "schema migration artifact path has no file name: {}",
            path.display()
        ))
    })?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| {
            BeadsError::internal(format!("system clock precedes Unix epoch: {error}"))
        })?
        .as_nanos();
    let mut staged = None;
    for attempt in 0_u16..=u16::MAX {
        let mut staged_name = OsString::from(".");
        staged_name.push(file_name);
        staged_name.push(format!(
            ".{operation}-{}-{nonce}-{attempt}.tmp",
            std::process::id()
        ));
        let staged_path = parent.join(staged_name);
        match open_private_file_new(&staged_path) {
            Ok(file) => {
                staged = Some((staged_path, file));
                break;
            }
            Err(BeadsError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    staged.ok_or_else(|| {
        BeadsError::internal(format!(
            "could not allocate a unique staged migration artifact beside {}",
            path.display()
        ))
    })
}

fn file_sha256(path: &Path) -> Result<String> {
    Ok(hex_digest(&Sha256::digest(read_receipt_bytes(path)?)))
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    serde_json::from_slice(&read_receipt_bytes(path)?).map_err(BeadsError::Json)
}

fn read_receipt_bytes(path: &Path) -> Result<Vec<u8>> {
    let metadata = secure_file_metadata(path)?.ok_or_else(|| {
        BeadsError::internal(format!(
            "schema migration receipt does not exist: {}",
            path.display()
        ))
    })?;
    if metadata.len() > MAX_RECEIPT_BYTES {
        return Err(BeadsError::internal(format!(
            "schema migration receipt exceeds 16 MiB: {}",
            path.display()
        )));
    }
    let mut file = File::open(path)?;
    if !same_file_identity(&metadata, &file.metadata()?) {
        return Err(BeadsError::internal(format!(
            "schema migration receipt changed identity while opening {}",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    Read::take(&mut file, MAX_RECEIPT_BYTES + 1).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_RECEIPT_BYTES {
        return Err(BeadsError::internal(format!(
            "schema migration receipt exceeds 16 MiB: {}",
            path.display()
        )));
    }
    let current = secure_file_metadata(path)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != metadata.len()
        || !same_file_identity(&metadata, &file.metadata()?)
        || current
            .as_ref()
            .is_none_or(|current| !same_file_identity(&metadata, current))
    {
        return Err(BeadsError::internal(format!(
            "schema migration receipt changed while reading {}",
            path.display()
        )));
    }
    Ok(bytes)
}

fn stable_raw_eq(left: &RawFamilyWitness, right: &RawFamilyWitness) -> bool {
    left.components
        .iter()
        .filter(|component| component.suffix != "-shm")
        .eq(right
            .components
            .iter()
            .filter(|component| component.suffix != "-shm"))
}

/// Observe one undo component without moving it. `true` means the live bytes
/// are still the receipt-bound applied component and must be quarantined;
/// `false` means quarantine/restoration has already accounted for them.
/// Both pre-exchange admission and the mutation loop use these exact rules.
fn undo_component_requires_quarantine(
    db_path: &Path,
    quarantine_dir: &Path,
    component: &RawComponentWitness,
    restored: &RawFamilyWitness,
) -> Result<bool> {
    let source = family_component_path(db_path, &component.suffix);
    let destination = backup_component_path(quarantine_dir, db_path, &component.suffix)?;
    let source_metadata = secure_file_metadata(&source)?;
    let destination_metadata = secure_file_metadata(&destination)?;

    if component.present {
        if let Some(metadata) = destination_metadata {
            verify_component_bytes(&destination, &metadata, component)?;
            if let Some(source_metadata) = source_metadata {
                let restored_component = component_for_suffix(restored, &component.suffix)?;
                if !restored_component.present {
                    return Err(BeadsError::internal(format!(
                        "schema migration undo found both quarantined and unexpected live \
                         copies for {}",
                        source.display()
                    )));
                }
                verify_component_bytes(&source, &source_metadata, restored_component)?;
            }
            return Ok(false);
        }
        let source_metadata = source_metadata.ok_or_else(|| {
            BeadsError::internal(format!(
                "schema migration undo cannot resume because both live and quarantined \
                 applied components are missing for {}",
                source.display()
            ))
        })?;
        verify_component_bytes(&source, &source_metadata, component)?;
        return Ok(true);
    }

    if destination_metadata.is_some() {
        return Err(BeadsError::internal(format!(
            "schema migration undo quarantine contains an unexpected component {}",
            destination.display()
        )));
    }
    if let Some(source_metadata) = source_metadata {
        let restored_component = component_for_suffix(restored, &component.suffix)?;
        if !restored_component.present {
            return Err(BeadsError::internal(format!(
                "schema migration undo found an unexpected live component {}",
                source.display()
            )));
        }
        verify_component_bytes(&source, &source_metadata, restored_component)?;
    }
    Ok(false)
}

fn quarantine_live_family_resuming(
    db_path: &Path,
    quarantine_dir: &Path,
    applied: &RawFamilyWitness,
    restored: &RawFamilyWitness,
) -> Result<()> {
    for component in &applied.components {
        if !undo_component_requires_quarantine(db_path, quarantine_dir, component, restored)? {
            continue;
        }
        let source = family_component_path(db_path, &component.suffix);
        let destination = backup_component_path(quarantine_dir, db_path, &component.suffix)?;
        rename_path_no_replace(&source, &destination)?;
        let quarantined_metadata = secure_file_metadata(&destination)?.ok_or_else(|| {
            BeadsError::internal(format!(
                "schema migration undo component disappeared after quarantine: {}",
                destination.display()
            ))
        })?;
        verify_component_bytes(&destination, &quarantined_metadata, component)?;
        set_file_permissions(&destination, None)?;
    }
    if let Some(parent) = db_path.parent() {
        sync_directory(parent)?;
    }
    sync_directory(quarantine_dir)
}

fn restore_backup_family_resuming(
    db_path: &Path,
    before_dir: &Path,
    expected: &RawFamilyWitness,
) -> Result<()> {
    for component in &expected.components {
        let destination = family_component_path(db_path, &component.suffix);
        let destination_metadata = secure_file_metadata(&destination)?;
        if !component.present {
            if destination_metadata.is_some() {
                return Err(BeadsError::internal(format!(
                    "schema migration restore found a live component that should be absent: {}",
                    destination.display()
                )));
            }
            continue;
        }
        let source = backup_component_path(before_dir, db_path, &component.suffix)?;
        if let Some(metadata) = destination_metadata {
            verify_component_bytes(&destination, &metadata, component)?;
            set_file_permissions(&destination, component.unix_mode)?;
        } else {
            copy_verified_restore_component_new(&source, &destination, component)?;
        }
    }
    if let Some(parent) = db_path.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

fn component_for_suffix<'a>(
    family: &'a RawFamilyWitness,
    suffix: &str,
) -> Result<&'a RawComponentWitness> {
    family
        .components
        .iter()
        .find(|component| component.suffix == suffix)
        .ok_or_else(|| {
            BeadsError::internal(format!(
                "schema migration witness omits required family suffix {suffix:?}"
            ))
        })
}

fn validate_raw_family_witness(family: &RawFamilyWitness) -> Result<()> {
    if family.components.len() != FAMILY_SUFFIXES.len() {
        return Err(BeadsError::internal(format!(
            "schema migration raw witness has {} components, expected {}",
            family.components.len(),
            FAMILY_SUFFIXES.len()
        )));
    }
    for (component, expected_suffix) in family.components.iter().zip(FAMILY_SUFFIXES) {
        let has_valid_hash = component.sha256.as_deref().is_some_and(|hash| {
            hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
        if component.suffix != *expected_suffix
            || (component.present && (component.length.is_none() || !has_valid_hash))
            || (!component.present
                && (component.length.is_some()
                    || component.sha256.is_some()
                    || component.unix_mode.is_some()))
        {
            return Err(BeadsError::internal(format!(
                "schema migration raw witness has an invalid component for suffix \
                 {expected_suffix:?}"
            )));
        }
    }
    Ok(())
}

fn verify_component_bytes(
    path: &Path,
    metadata: &fs::Metadata,
    expected: &RawComponentWitness,
) -> Result<()> {
    let (length, sha256) = hash_regular_file(path, metadata)?;
    if !expected.present
        || expected.length != Some(length)
        || expected.sha256.as_deref() != Some(&sha256)
    {
        return Err(BeadsError::internal(format!(
            "schema migration component does not match its receipt: {}",
            path.display()
        )));
    }
    Ok(())
}

fn validate_run_id(run_id: &str) -> Result<()> {
    if run_id.is_empty()
        || run_id == "."
        || run_id == ".."
        || run_id.contains('/')
        || run_id.contains('\\')
    {
        return Err(BeadsError::internal(format!(
            "invalid schema migration run id {run_id:?}"
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn open_private_file_new(path: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(BeadsError::Io)
}

#[cfg(not(unix))]
fn open_private_file_new(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(BeadsError::Io)
}

#[cfg(unix)]
fn set_private_directory_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(BeadsError::Io)
}

#[cfg(not(unix))]
fn set_private_directory_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_file_permissions(path: &Path, restored_unix_mode: Option<u32>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = restored_unix_mode.unwrap_or(0o600) & 0o7777;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(BeadsError::Io)
}

#[cfg(not(unix))]
fn set_file_permissions(_path: &Path, _restored_unix_mode: Option<u32>) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(BeadsError::Io)
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    mod startup_migration_fence {
        use super::*;
        use std::collections::BTreeMap;

        /// These are receipt-classification fixtures, not SQLite recovery
        /// proofs. Deliberately unreadable main bytes and absent backup files
        /// detect an accidental engine open or archived-payload scan here.
        /// The CLI regressions cover real schema-19 WAL crash-state families.
        struct ReceiptRun {
            beads_dir: PathBuf,
            db_path: PathBuf,
            run_dir: PathBuf,
            prepared: PreparedMigrationReceipt,
            logical_after: LogicalDatabaseWitness,
        }

        impl ReceiptRun {
            fn new(beads_dir: &Path, db_path: &Path, run_id: &str) -> Self {
                Self::migrating(beads_dir, db_path, run_id, 19, 19)
            }

            fn migrating(
                beads_dir: &Path,
                db_path: &Path,
                run_id: &str,
                from_version: u32,
                to_version: u32,
            ) -> Self {
                fs::create_dir_all(beads_dir).unwrap();
                fs::create_dir_all(db_path.parent().unwrap()).unwrap();
                if !db_path.exists() {
                    fs::write(db_path, b"receipt tests must not open SQLite").unwrap();
                }
                let forecast: MigrationForecast = serde_json::from_value(serde_json::json!({
                    "from_version": from_version,
                    "to_version": to_version,
                    "content_hash_rows_rebuilt": 0,
                    "gate_result_history_created": false,
                    "post_migration_maintenance": true,
                }))
                .unwrap();
                let logical_before = LogicalDatabaseWitness {
                    user_version: from_version,
                    integrity_check: "page 54 is never used".to_owned(),
                    schema_sha256: "1".repeat(64),
                    contents_sha256: "2".repeat(64),
                    tables: Vec::new(),
                };
                let database_path = db_path.display().to_string();
                let prepared = PreparedMigrationReceipt {
                    schema_version: PREPARED_SCHEMA.to_owned(),
                    run_id: run_id.to_owned(),
                    plan_token: compute_plan_token(&database_path, &logical_before, &forecast)
                        .unwrap(),
                    database_path,
                    marked_at: "2026-11-07T12:00:00Z".to_owned(),
                    forecast,
                    raw_before: raw_family_witness(db_path).unwrap(),
                    logical_before: logical_before.clone(),
                };
                let logical_after = LogicalDatabaseWitness {
                    user_version: to_version,
                    integrity_check: "ok".to_owned(),
                    ..logical_before
                };
                let run_dir = migration_runs_root(beads_dir).join(run_id);
                ensure_new_directory(&run_dir).unwrap();
                write_json_new(&run_dir.join("prepared.json"), &prepared).unwrap();
                Self {
                    beads_dir: beads_dir.to_owned(),
                    db_path: db_path.to_owned(),
                    run_dir,
                    prepared,
                    logical_after,
                }
            }

            fn commit_ready(&self) {
                persist_commit_ready_marker(
                    &self.run_dir,
                    &self.db_path,
                    &self.logical_after,
                    ReviewedSchemaMigrationEffectsReceipt {
                        from_version: self.prepared.forecast.from_version,
                        to_version: self.prepared.forecast.to_version,
                        content_hash_rows_rebuilt: 0,
                        gate_result_history_created: false,
                        prerequisites_column_added: false,
                        gate_reporter_columns_added: false,
                        comment_revisions_added: false,
                        dependency_type_key_added: false,
                        legacy_v15_tables_converted: false,
                        schema19_runtime_upgrade: None,
                        post_migration_maintenance_completed: true,
                    },
                )
                .unwrap();
            }

            /// The receipts a writer from before the commit-ready marker
            /// left for a completed run: the marker this fixture needed to
            /// build them moves outside the workspace.
            fn without_commit_ready_marker(&self, outside: &Path) {
                fs::rename(
                    self.run_dir.join("commit-ready.json"),
                    outside.join("commit-ready.json"),
                )
                .unwrap();
            }

            fn applied(&self) -> AppliedMigrationReceipt {
                let marker: CommitReadyMigrationReceipt =
                    read_json(&self.run_dir.join("commit-ready.json")).unwrap();
                let applied = AppliedMigrationReceipt {
                    schema_version: APPLIED_SCHEMA.to_owned(),
                    run_id: marker.run_id,
                    database_path: marker.database_path,
                    plan_token: marker.plan_token,
                    prepared_receipt_sha256: marker.prepared_receipt_sha256,
                    marked_at: marker.marked_at,
                    forecast: marker.forecast,
                    effects: marker.effects,
                    raw_before: marker.raw_before.clone(),
                    logical_before: marker.logical_before,
                    raw_after: Some(marker.raw_before),
                    logical_after: Some(marker.logical_after),
                    attested: true,
                    attestation_errors: Vec::new(),
                    undo_command: format!("br doctor migrate-schema undo {}", self.prepared.run_id),
                };
                write_json_new(&self.run_dir.join("applied.json"), &applied).unwrap();
                applied
            }

            fn failed(&self, restored: bool) {
                let failed = FailedMigrationReceipt {
                    schema_version: FAILED_SCHEMA.to_owned(),
                    run_id: self.prepared.run_id.clone(),
                    database_path: self.prepared.database_path.clone(),
                    plan_token: self.prepared.plan_token.clone(),
                    marked_at: self.prepared.marked_at.clone(),
                    error: "interrupted pre-install intent".to_owned(),
                    failed_stage: None,
                    raw_before: self.prepared.raw_before.clone(),
                    logical_before: self.prepared.logical_before.clone(),
                    raw_observed_after_failure: restored.then(|| self.prepared.raw_before.clone()),
                    logical_observed_after_failure: restored
                        .then(|| self.prepared.logical_before.clone()),
                };
                write_json_new(&self.run_dir.join("failed.json"), &failed).unwrap();
            }

            fn preinstall_restored(&self) {
                let marker = read_json(&self.run_dir.join("commit-ready.json")).unwrap();
                persist_preinstall_restored_marker(
                    &self.run_dir,
                    &marker,
                    self.prepared.raw_before.clone(),
                    self.prepared.logical_before.clone(),
                )
                .unwrap();
            }

            fn undo_prepared(&self, applied: &AppliedMigrationReceipt) -> UndoReceipt {
                let receipt = UndoReceipt {
                    schema_version: UNDO_SCHEMA.to_owned(),
                    run_id: applied.run_id.clone(),
                    dry_run: false,
                    database_path: applied.database_path.clone(),
                    quarantine_path: self
                        .run_dir
                        .join("undo-quarantine/undo-receipt-fixture")
                        .display()
                        .to_string(),
                    applied_receipt_sha256: file_sha256(&self.run_dir.join("applied.json"))
                        .unwrap(),
                    raw_expected_before: applied.raw_before.clone(),
                    logical_expected_before: applied.logical_before.clone(),
                    raw_live_before_undo: applied.raw_after.clone().unwrap(),
                    logical_live_before_undo: applied.logical_after.clone(),
                    raw_restored: None,
                    logical_restored: None,
                };
                write_json_new(&self.run_dir.join("undo-prepared.json"), &receipt).unwrap();
                receipt
            }

            fn admit(&self) -> Result<()> {
                refuse_incomplete_database_transition(&self.beads_dir, &self.db_path)
            }

            fn refused_without_changes(&self) -> String {
                let before = file_bytes(&self.beads_dir);
                let error = self
                    .admit()
                    .expect_err("unfinished state must fence startup");
                assert!(matches!(&error, BeadsError::SyncConflict { .. }));
                assert_eq!(file_bytes(&self.beads_dir), before);
                let message = error.to_string();
                assert!(message.contains(&self.prepared.run_id), "{message}");
                message
            }
        }

        /// A completed run from a writer that predates the commit-ready
        /// marker is admitted without touching its receipts (#663).
        #[test]
        fn pre_marker_completed_run_is_admitted_unchanged() {
            let temp = TempDir::new().unwrap();
            let beads = temp.path().join(".beads");
            let run = ReceiptRun::migrating(&beads, &beads.join("beads.db"), "pre-marker", 14, 17);
            run.commit_ready();
            run.applied();
            run.without_commit_ready_marker(temp.path());
            let before = file_bytes(&beads);
            run.admit()
                .expect("a verified historical completion is not an open transition");
            assert_eq!(file_bytes(&beads), before);
        }

        /// Only that exact historical shape skips the marker: a newer target,
        /// an unattested apply, or a broken receipt chain still fences.
        #[test]
        fn markerless_runs_outside_the_historical_shape_still_fence() {
            let temp = TempDir::new().unwrap();
            let beads = temp.path().join(".beads");
            let run = ReceiptRun::migrating(&beads, &beads.join("beads.db"), "modern", 17, 19);
            run.commit_ready();
            run.applied();
            run.without_commit_ready_marker(temp.path());
            run.refused_without_changes();

            let temp = TempDir::new().unwrap();
            let beads = temp.path().join(".beads");
            let run = ReceiptRun::migrating(&beads, &beads.join("beads.db"), "unattested", 14, 17);
            run.commit_ready();
            let mut applied = run.applied();
            applied.attested = false;
            applied.attestation_errors = vec!["post-install witness mismatch".to_owned()];
            fs::write(
                run.run_dir.join("applied.json"),
                serde_json::to_vec(&applied).unwrap(),
            )
            .unwrap();
            run.without_commit_ready_marker(temp.path());
            run.refused_without_changes();

            let temp = TempDir::new().unwrap();
            let beads = temp.path().join(".beads");
            let run =
                ReceiptRun::migrating(&beads, &beads.join("beads.db"), "broken-chain", 14, 17);
            run.commit_ready();
            run.applied();
            run.without_commit_ready_marker(temp.path());
            let prepared_path = run.run_dir.join("prepared.json");
            let mut prepared = fs::read(&prepared_path).unwrap();
            prepared.push(b'\n');
            fs::write(&prepared_path, prepared).unwrap();
            run.refused_without_changes();
        }

        fn file_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
            let mut files = BTreeMap::new();
            let mut directories = vec![root.to_owned()];
            while let Some(directory) = directories.pop() {
                for entry in fs::read_dir(directory).unwrap() {
                    let entry = entry.unwrap();
                    if entry.file_type().unwrap().is_dir() {
                        directories.push(entry.path());
                    } else {
                        files.insert(entry.path(), fs::read(entry.path()).unwrap());
                    }
                }
            }
            files
        }

        fn fixture() -> (TempDir, ReceiptRun) {
            let temp = tempfile::tempdir().unwrap();
            let beads = temp.path().join(".beads");
            let run = ReceiptRun::new(&beads, &beads.join("beads.db"), "receipt-run");
            (temp, run)
        }

        #[test]
        fn prepared_only_is_safe_but_commit_ready_fences_even_a_missing_main() {
            let (_temp, run) = fixture();
            run.admit().unwrap();
            run.commit_ready();
            let message = run.refused_without_changes();
            assert!(message.contains("migrate-schema apply"), "{message}");
            assert!(message.contains(&run.prepared.plan_token));

            fs::rename(&run.db_path, run.run_dir.join("retained-main.db")).unwrap();
            assert!(
                run.refused_without_changes()
                    .contains("migrate-schema apply")
            );
            assert!(
                !run.db_path.exists(),
                "admission must never recreate the main"
            );
        }

        #[test]
        fn private_observation_is_noncreating_and_preserves_observation_errors() {
            let temp = tempfile::tempdir().unwrap();
            let beads = temp.path().join(".beads");
            fs::create_dir(&beads).unwrap();
            let database = beads.join("beads.db");
            fs::write(&database, b"no engine may open this payload").unwrap();
            let before = file_bytes(&beads);
            let result = with_database_transition_observation(&beads, &database, || Ok(42));
            assert_eq!(result.unwrap(), 42);
            let error = with_database_transition_observation::<()>(&beads, &database, || {
                Err(BeadsError::internal("private observation failed"))
            })
            .unwrap_err();
            assert!(error.to_string().contains("private observation failed"));
            assert_eq!(file_bytes(&beads), before);
            assert!(!beads.join(".br_recovery").exists());
        }

        #[test]
        fn private_observation_refuses_pending_state_before_dispatch() {
            let (_temp, run) = fixture();
            run.commit_ready();
            let called = std::cell::Cell::new(false);
            let before = file_bytes(&run.beads_dir);
            let error = with_database_transition_observation(&run.beads_dir, &run.db_path, || {
                called.set(true);
                Ok(())
            })
            .unwrap_err();
            assert!(!called.get());
            assert!(error.to_string().contains(&run.prepared.run_id));
            assert!(error.to_string().contains("migrate-schema apply"));
            assert_eq!(file_bytes(&run.beads_dir), before);
        }

        #[test]
        fn private_observation_detects_a_whole_apply_and_undo_after_an_absent_root() {
            let temp = tempfile::tempdir().unwrap();
            let beads = temp.path().join(".beads");
            fs::create_dir(&beads).unwrap();
            let database = beads.join("beads.db");
            fs::write(&database, b"private observation source").unwrap();
            let error = with_database_transition_observation(&beads, &database, || {
                let run = ReceiptRun::new(&beads, &database, "during-observation");
                run.commit_ready();
                let applied = run.applied();
                let mut undo = run.undo_prepared(&applied);
                undo.raw_restored = Some(undo.raw_expected_before.clone());
                undo.logical_restored = Some(undo.logical_expected_before.clone());
                write_json_new(&run.run_dir.join("undone.json"), &undo).unwrap();
                // Both endpoints are individually safe, but an observation
                // between the member moves must never escape as a result.
                run.admit().unwrap();
                Ok("unqualified intermediate result")
            })
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("receipts changed during private observation"),
                "{error}"
            );
        }

        #[test]
        fn private_observation_binds_removed_runs_and_marker_content() {
            for change in ["removed-run", "changed-content"] {
                let (temp, run) = fixture();
                run.commit_ready();
                run.applied();
                let error =
                    with_database_transition_observation(&run.beads_dir, &run.db_path, || {
                        if change == "removed-run" {
                            fs::rename(&run.run_dir, temp.path().join("retained-run")).unwrap();
                        } else {
                            // Whitespace changes keep the receipt valid and
                            // its semantic fields equal, but change its epoch.
                            let path = run.run_dir.join("applied.json");
                            let mut file = OpenOptions::new().append(true).open(path).unwrap();
                            file.write_all(b"\n").unwrap();
                        }
                        Ok(())
                    })
                    .unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("receipts changed during private observation"),
                    "{change}: {error}"
                );
            }
        }

        #[test]
        fn private_observation_bounds_receipt_reads_before_hashing() {
            let (_temp, run) = fixture();
            let path = run.run_dir.join("applied.json");
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap();
            file.set_len(MAX_RECEIPT_BYTES + 1).unwrap();
            let error =
                with_database_transition_observation::<()>(&run.beads_dir, &run.db_path, || {
                    panic!("oversized receipts must refuse before private capture")
                })
                .unwrap_err();
            assert!(error.to_string().contains("exceeds 16 MiB"), "{error}");
            assert_eq!(fs::metadata(path).unwrap().len(), MAX_RECEIPT_BYTES + 1);
        }

        #[test]
        fn exact_restored_failure_allows_retry_and_later_generations() {
            let (_temp, first) = fixture();
            first.commit_ready();
            first.failed(true);
            first.admit().unwrap();
            let retry = ReceiptRun::new(&first.beads_dir, &first.db_path, "retry-run");
            retry.commit_ready();
            retry.applied();
            retry.admit().unwrap();
            // The receipt fence is historical. Its terminal classification
            // must not rehash today's payload or require archived DB copies.
            fs::write(&retry.db_path, b"later database generation").unwrap();
            fs::write(family_component_path(&retry.db_path, "-wal"), b"later WAL").unwrap();
            retry.admit().unwrap();
            assert!(!retry.run_dir.join("before").exists());
        }

        #[test]
        fn a_failure_without_exact_restoration_remains_fenced() {
            let (_temp, run) = fixture();
            run.commit_ready();
            run.failed(false);
            assert!(
                run.refused_without_changes()
                    .contains("migrate-schema apply")
            );
            let failed_path = run.run_dir.join("failed.json");
            let mut failed: FailedMigrationReceipt = read_json(&failed_path).unwrap();
            let mut changed = run.prepared.raw_before.clone();
            changed.components[0].sha256 = Some("3".repeat(64));
            failed.raw_observed_after_failure = Some(changed);
            fs::write(&failed_path, serde_json::to_vec(&failed).unwrap()).unwrap();
            assert!(
                run.refused_without_changes()
                    .contains("migrate-schema apply")
            );
        }

        #[test]
        fn preinstall_restoration_preserves_failure_history_and_allows_later_generations() {
            let (_temp, first) = fixture();
            first.commit_ready();
            first.failed(false);
            first.refused_without_changes();
            let failed_path = first.run_dir.join("failed.json");
            let failure_history = fs::read(&failed_path).unwrap();
            first.preinstall_restored();
            first.admit().unwrap();
            assert_eq!(fs::read(&failed_path).unwrap(), failure_history);

            let retry = ReceiptRun::new(&first.beads_dir, &first.db_path, "restored-retry-run");
            retry.commit_ready();
            retry.applied();
            retry.admit().unwrap();
            fs::write(&retry.db_path, b"later authoritative tracker work").unwrap();
            fs::write(
                family_component_path(&retry.db_path, "-wal"),
                b"later WAL work",
            )
            .unwrap();
            retry.admit().unwrap();
            assert_eq!(fs::read(&failed_path).unwrap(), failure_history);
            assert!(!first.run_dir.join("before").exists());
        }

        #[test]
        fn private_observation_binds_preinstall_restoration_completion() {
            let (_temp, run) = fixture();
            run.commit_ready();
            // The legacy exact-restoration failure is already safe. Adding
            // its explicit terminal receipt during capture still changes the
            // observed generation and must prevent publication of that view.
            run.failed(true);
            let failure_history = fs::read(run.run_dir.join("failed.json")).unwrap();
            let error = with_database_transition_observation(&run.beads_dir, &run.db_path, || {
                run.preinstall_restored();
                run.admit().unwrap();
                Ok("view captured across restoration completion")
            })
            .expect_err("the new terminal receipt participates in observation fencing");
            assert!(
                error
                    .to_string()
                    .contains("receipts changed during private observation"),
                "{error}"
            );
            assert_eq!(
                fs::read(run.run_dir.join("failed.json")).unwrap(),
                failure_history
            );
        }

        #[test]
        #[allow(clippy::too_many_lines)]
        fn preinstall_restoration_refuses_unbound_or_conflicting_completion() {
            for damage in [
                "truncated",
                "unknown-field",
                "schema",
                "route",
                "token",
                "raw",
                "logical",
                "prepared-hash",
                "commit-ready-hash",
                "failed-hash",
                "missing-failure",
                "applied.json",
                "undo-prepared.json",
                "undone.json",
            ] {
                let (temp, run) = fixture();
                run.commit_ready();
                run.failed(false);
                run.preinstall_restored();
                run.admit().unwrap();
                let path = run.run_dir.join("preinstall-restored.json");
                match damage {
                    "truncated" => fs::write(&path, b"{").unwrap(),
                    "unknown-field" => {
                        let mut receipt: serde_json::Value = read_json(&path).unwrap();
                        receipt["unreviewed_completion"] = true.into();
                        fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
                    }
                    "prepared-hash" | "commit-ready-hash" | "failed-hash" => {
                        let name = match damage {
                            "prepared-hash" => "prepared.json",
                            "commit-ready-hash" => "commit-ready.json",
                            _ => "failed.json",
                        };
                        // Keep the dependency semantically valid: its exact
                        // retained bytes, not only identity fields, are bound.
                        OpenOptions::new()
                            .append(true)
                            .open(run.run_dir.join(name))
                            .unwrap()
                            .write_all(b"\n")
                            .unwrap();
                    }
                    "missing-failure" => {
                        fs::rename(
                            run.run_dir.join("failed.json"),
                            run.run_dir.join("retained-failure-evidence.json"),
                        )
                        .unwrap();
                    }
                    "applied.json" => {
                        let applied = run.applied();
                        let args = DoctorMigrateSchemaUndoArgs {
                            run_id: applied.run_id.clone(),
                            dry_run: false,
                            json: false,
                        };
                        let error = validate_applied_receipt_for_path(
                            &applied,
                            &args,
                            &run.db_path,
                            &run.run_dir,
                        )
                        .expect_err("explicit undo must refuse conflicting terminal receipts too");
                        assert!(error.to_string().contains("conflicts"), "{error}");
                    }
                    "undo-prepared.json" | "undone.json" => {
                        write_json_new(
                            &run.run_dir.join(damage),
                            &serde_json::json!({ "database_path": &run.prepared.database_path }),
                        )
                        .unwrap();
                    }
                    _ => {
                        let mut receipt: PreinstallRestoredMigrationReceipt =
                            read_json(&path).unwrap();
                        match damage {
                            "schema" => receipt.schema_version = "unreviewed-contract".to_owned(),
                            "route" => {
                                receipt.database_path =
                                    temp.path().join("other.db").display().to_string();
                            }
                            "token" => receipt.plan_token = "unreviewed-token".to_owned(),
                            "raw" => {
                                receipt.raw_restored.components[0].sha256 = Some("3".repeat(64));
                            }
                            "logical" => receipt.logical_restored.contents_sha256 = "4".repeat(64),
                            _ => unreachable!(),
                        }
                        fs::write(&path, serde_json::to_vec(&receipt).unwrap()).unwrap();
                    }
                }
                let error = run.refused_without_changes();
                assert!(
                    error.contains("incomplete or unverifiable"),
                    "{damage}: {error}"
                );
            }
        }

        #[test]
        fn completed_undo_supersedes_its_prepared_intent_without_binding_later_writes() {
            let (_temp, run) = fixture();
            run.commit_ready();
            let applied = run.applied();
            run.admit().unwrap();
            let mut receipt = run.undo_prepared(&applied);
            assert!(
                run.refused_without_changes()
                    .contains("migrate-schema undo")
            );
            receipt.raw_restored = Some(receipt.raw_expected_before.clone());
            receipt.logical_restored = Some(receipt.logical_expected_before.clone());
            write_json_new(&run.run_dir.join("undone.json"), &receipt).unwrap();
            run.admit().unwrap();
            fs::write(&run.db_path, b"writes after a completed undo").unwrap();
            run.admit().unwrap();

            // A completion for another quarantine cannot dismiss this intent.
            receipt.quarantine_path = run
                .run_dir
                .join("undo-quarantine/another-generation")
                .display()
                .to_string();
            fs::write(
                run.run_dir.join("undone.json"),
                serde_json::to_vec(&receipt).unwrap(),
            )
            .unwrap();
            assert!(run.refused_without_changes().contains("prepared family"));
        }

        #[test]
        fn apply_admission_requires_completed_undo_for_every_matching_route() {
            let (_temp, run) = fixture();
            refuse_apply_during_unfinished_undo(&run.beads_dir, &run.db_path).unwrap();
            run.commit_ready();
            // Apply must still be able to resume its own unfinished intent.
            refuse_apply_during_unfinished_undo(&run.beads_dir, &run.db_path).unwrap();
            let applied = run.applied();
            let mut receipt = run.undo_prepared(&applied);
            let other = run.beads_dir.join("other.db");
            fs::write(&other, b"unrelated database route").unwrap();
            let equivalent = run.beads_dir.join(".").join("beads.db");
            let before = file_bytes(&run.beads_dir);
            for path in [&run.db_path, &equivalent] {
                let error = refuse_apply_during_unfinished_undo(&run.beads_dir, path)
                    .expect_err("apply must wait for the canonically routed undo");
                assert!(matches!(&error, BeadsError::SyncConflict { .. }));
                assert!(
                    error
                        .to_string()
                        .contains("migrate-schema undo receipt-run")
                );
            }
            refuse_apply_during_unfinished_undo(&run.beads_dir, &other).unwrap();
            assert_eq!(file_bytes(&run.beads_dir), before);

            receipt.raw_restored = Some(receipt.raw_expected_before.clone());
            receipt.logical_restored = Some(receipt.logical_expected_before.clone());
            write_json_new(&run.run_dir.join("undone.json"), &receipt).unwrap();
            fs::write(&run.db_path, b"a later generation after completed undo").unwrap();
            refuse_apply_during_unfinished_undo(&run.beads_dir, &run.db_path).unwrap();
            assert!(
                !run.run_dir.join("before").exists(),
                "historical completion admission must not inspect archived database payloads"
            );
        }

        #[test]
        fn apply_admission_refuses_orphan_and_inconsistent_undo_receipts() {
            for damage in [
                "missing-commit-ready",
                "truncated-completion",
                "different-quarantine",
            ] {
                let (_temp, run) = fixture();
                run.commit_ready();
                let applied = run.applied();
                let mut receipt = run.undo_prepared(&applied);
                match damage {
                    "missing-commit-ready" => {
                        fs::rename(
                            run.run_dir.join("commit-ready.json"),
                            run.run_dir.join("retained-commit-ready.json"),
                        )
                        .unwrap();
                    }
                    "truncated-completion" => {
                        fs::write(run.run_dir.join("undone.json"), b"{").unwrap();
                    }
                    "different-quarantine" => {
                        receipt.raw_restored = Some(receipt.raw_expected_before.clone());
                        receipt.logical_restored = Some(receipt.logical_expected_before.clone());
                        receipt.quarantine_path = run
                            .run_dir
                            .join("undo-quarantine/unrelated-undo")
                            .display()
                            .to_string();
                        write_json_new(&run.run_dir.join("undone.json"), &receipt).unwrap();
                    }
                    _ => unreachable!(),
                }
                let before = file_bytes(&run.beads_dir);
                let error = refuse_apply_during_unfinished_undo(&run.beads_dir, &run.db_path)
                    .expect_err("unverifiable undo cannot authorize another apply");
                assert!(
                    matches!(&error, BeadsError::SyncConflict { .. }),
                    "{damage}: {error}"
                );
                assert_eq!(file_bytes(&run.beads_dir), before, "{damage}");
            }
        }

        #[test]
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        #[allow(
            clippy::too_many_lines,
            reason = "the real release apply/undo boundaries and preserved file families form one regression"
        )]
        fn schema19_apply_waits_for_undo_completion_before_reusing_original_plan() {
            let temp = TempDir::new().unwrap();
            let beads_dir = temp.path().join(".beads");
            fs::create_dir(&beads_dir).unwrap();
            let db_path = beads_dir.join("beads.db");
            let fixture = include_bytes!(
                "../../../../tests/fixtures/schema_migration/schema19_v076_workflows.db.gz"
            );
            let mut released = Vec::new();
            flate2::read::GzDecoder::new(&fixture[..])
                .read_to_end(&mut released)
                .unwrap();
            fs::write(&db_path, released).unwrap();
            let migration = MigrationContext {
                write_authority: Arc::new(
                    crate::sync::blocking_database_family_write_lock_with_timeout(
                        &beads_dir,
                        &db_path,
                        Some(1000),
                    )
                    .unwrap(),
                ),
                beads_dir,
                db_path,
            };
            let plan = build_observational_plan(&migration.db_path).unwrap();
            assert_eq!(
                (plan.from_version, plan.to_version),
                (19, u32::try_from(CURRENT_SCHEMA_VERSION).unwrap())
            );
            let token = plan.plan_token.as_deref().unwrap();
            let (applied, _) = apply_with_plan_token(token, &migration).unwrap();
            let run_dir = migration_runs_root(&migration.beads_dir).join(&applied.run_id);
            let args = DoctorMigrateSchemaUndoArgs {
                run_id: applied.run_id.clone(),
                dry_run: false,
                json: false,
            };
            let mut prepared =
                build_undo_preview(&args, &migration.beads_dir, &migration.db_path).unwrap();
            prepared.dry_run = false;
            write_json_new(&run_dir.join("undo-prepared.json"), &prepared).unwrap();

            // Exercise both the still-applied and fully restored generations.
            // The second boundary is after byte restoration but before the
            // durable terminal receipt; its old plan token is valid again.
            for restored in [false, true] {
                if restored {
                    execute_undo(&args, &migration).unwrap();
                    assert_eq!(
                        raw_family_witness(&migration.db_path).unwrap(),
                        applied.raw_before
                    );
                    fs::rename(
                        run_dir.join("undone.json"),
                        run_dir.join("undone.interruption-evidence.json"),
                    )
                    .unwrap();
                    assert_eq!(
                        build_observational_plan(&migration.db_path)
                            .unwrap()
                            .plan_token,
                        plan.plan_token,
                        "the restored generation must reproduce the original token to expose the bug"
                    );
                }
                let before = file_bytes(&migration.beads_dir);
                let raw = raw_family_witness(&migration.db_path).unwrap();
                for requested in [token, "unrelated-precomputed-plan-token"] {
                    let error = apply_with_plan_token(requested, &migration)
                        .expect_err("unfinished undo must precede every apply token");
                    assert!(matches!(&error, BeadsError::SyncConflict { .. }));
                    assert!(
                        error
                            .to_string()
                            .contains(&format!("migrate-schema undo {}", applied.run_id)),
                        "{error}"
                    );
                    assert_eq!(file_bytes(&migration.beads_dir), before);
                    assert_eq!(raw_family_witness(&migration.db_path).unwrap(), raw);
                    assert_eq!(
                        migration_receipt_directories(&migration.beads_dir, &migration.db_path)
                            .unwrap()
                            .runs,
                        vec![run_dir.clone()],
                        "refused apply must not allocate a second run"
                    );
                }
            }

            execute_undo(&args, &migration).unwrap();
            assert_eq!(
                raw_family_witness(&migration.db_path).unwrap(),
                applied.raw_before
            );
            let (reapplied, _) = apply_with_plan_token(token, &migration).unwrap();
            assert_ne!(reapplied.run_id, applied.run_id);
            assert_eq!(reapplied.logical_before, plan.logical_witness);
            assert!(reapplied.attested);
            refuse_incomplete_database_transition(&migration.beads_dir, &migration.db_path)
                .expect("completed undo must not strand the subsequent upgrade");
        }

        #[test]
        fn unattested_apply_requires_undo_even_with_a_valid_receipt_chain() {
            let (_temp, run) = fixture();
            run.commit_ready();
            let mut applied = run.applied();
            applied.attested = false;
            applied.attestation_errors = vec!["post-install attestation failed".to_owned()];
            fs::write(
                run.run_dir.join("applied.json"),
                serde_json::to_vec(&applied).unwrap(),
            )
            .unwrap();
            assert!(
                run.refused_without_changes()
                    .contains("migrate-schema undo")
            );
        }

        #[test]
        fn malformed_and_mismatched_completion_chains_never_admit_startup() {
            for damage in [
                "truncated",
                "foreign-contract",
                "missing-parent",
                "changed-parent",
            ] {
                let (_temp, run) = fixture();
                run.commit_ready();
                let mut applied = run.applied();
                match damage {
                    "truncated" => {
                        fs::write(run.run_dir.join("applied.json"), b"{\"database_path\":")
                            .unwrap();
                    }
                    "foreign-contract" => {
                        applied.schema_version =
                            "br.doctor.schema_migration.applied.v999".to_owned();
                        fs::write(
                            run.run_dir.join("applied.json"),
                            serde_json::to_vec(&applied).unwrap(),
                        )
                        .unwrap();
                    }
                    "missing-parent" => {
                        fs::rename(
                            run.run_dir.join("prepared.json"),
                            run.run_dir.join("retained-prepared.json"),
                        )
                        .unwrap();
                    }
                    "changed-parent" => {
                        let mut prepared = run.prepared.clone();
                        prepared.marked_at = "2026-11-08T00:00:00Z".to_owned();
                        fs::write(
                            run.run_dir.join("prepared.json"),
                            serde_json::to_vec(&prepared).unwrap(),
                        )
                        .unwrap();
                    }
                    _ => unreachable!(),
                }
                run.refused_without_changes();
            }
        }

        #[test]
        fn only_the_exact_database_route_is_fenced() {
            let (temp, run) = fixture();
            run.commit_ready();
            let other = run.beads_dir.join("other.db");
            fs::write(&other, b"another routed database").unwrap();
            refuse_incomplete_database_transition(&run.beads_dir, &other).unwrap();
            let equivalent = run.beads_dir.join(".").join("beads.db");
            assert!(refuse_incomplete_database_transition(&run.beads_dir, &equivalent).is_err());

            let foreign_parent = temp.path().join("foreign-route");
            let foreign = ReceiptRun::new(
                &run.beads_dir,
                &foreign_parent.join("beads.db"),
                "foreign-run",
            );
            foreign.commit_ready();
            fs::rename(&foreign_parent, temp.path().join("retained-foreign-route")).unwrap();
            refuse_incomplete_database_transition(&run.beads_dir, &other).unwrap();
        }

        #[test]
        fn receipt_route_uses_the_writer_authority_relative_path_identity() {
            let relative = Path::new("br-receipt-route-identity-test.db");
            let requested = crate::sync::canonical_database_authority_path(relative).unwrap();
            assert!(
                migration_receipt_matches_route(relative.to_str().unwrap(), &requested).unwrap()
            );
            assert!(
                migration_receipt_matches_route(&requested.display().to_string(), &requested)
                    .unwrap()
            );
        }
    }

    #[test]
    fn recovery_556_evidence_follows_nondefault_database_parent() {
        let root = tempfile::tempdir().unwrap();
        let ambient = root.path().join("ambient/.beads");
        let selected = root.path().join("external");
        fs::create_dir_all(&ambient).unwrap();
        fs::create_dir_all(&selected).unwrap();
        let directory = recovery_artifacts_dir(&selected.join("nondefault.db")).unwrap();
        assert_eq!(directory, fs::canonicalize(&selected).unwrap());
        assert_ne!(directory, fs::canonicalize(&ambient).unwrap());
        assert!(!ambient.join(".br_recovery").exists());
    }

    #[test]
    fn recovery_556_bare_relative_filename_uses_current_directory_without_chdir() {
        let directory = recovery_artifacts_dir(Path::new("nondefault.db")).unwrap();
        assert_eq!(directory, fs::canonicalize(".").unwrap());
    }

    #[test]
    fn recovery_556_evidence_resolution_does_not_create_a_missing_database() {
        let root = tempfile::tempdir().unwrap();
        let selected = root.path().join("missing.db");
        assert_eq!(
            recovery_artifacts_dir(&selected).unwrap(),
            fs::canonicalize(root.path()).unwrap()
        );
        assert!(!selected.exists());
    }

    /// #507: framed WALs are no longer refused up front; the private index is
    /// verified against the committed frames instead. An index that does not
    /// expose them is a conflict (never authority to rebuild from JSONL), and
    /// the check reads the family without changing a byte of it.
    #[test]
    fn recovery_507_unverified_private_index_is_a_conflict_not_corruption() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("framed.db");
        recovery_561_main(&db, 4096);
        let header = recovery_561_wal_header(4096, false, 0);
        let mut frame = vec![0_u8; 24 + 4096];
        frame[..4].copy_from_slice(&1_u32.to_be_bytes());
        frame[4..8].copy_from_slice(&1_u32.to_be_bytes());
        frame[8..16].copy_from_slice(&header[16..24]);
        let state = sqlite_wal_checksum(
            &frame[..8],
            [
                u32::from_be_bytes(header[24..28].try_into().unwrap()),
                u32::from_be_bytes(header[28..32].try_into().unwrap()),
            ],
            false,
        );
        let state = sqlite_wal_checksum(&frame[24..], state, false);
        frame[16..20].copy_from_slice(&state[0].to_be_bytes());
        frame[20..24].copy_from_slice(&state[1].to_be_bytes());
        fs::write(
            family_component_path(&db, "-wal"),
            [header.as_slice(), &frame].concat(),
        )
        .unwrap();
        // #507's poison: initialized, zero page size, no frames, no salts.
        let mut shm = vec![0_u8; 32_768];
        for copy in [0, 48] {
            shm[copy..copy + 4].copy_from_slice(&3_007_000_u32.to_ne_bytes());
            shm[copy + 12] = 1;
        }
        fs::write(family_component_path(&db, "-shm"), &shm).unwrap();
        let before = recovery_family_witness(&db).unwrap();
        let index = component_for_suffix(&before, "-shm").unwrap();
        let error = verify_private_index_covers_committed_wal(&db, index).unwrap_err();
        assert!(matches!(error, BeadsError::SyncConflict { .. }), "{error}");
        assert!(
            error.to_string().contains("nothing was published"),
            "{error}"
        );
        assert_eq!(recovery_family_witness(&db).unwrap(), before);
    }

    fn recovery_561_main(path: &Path, page_size: u32) {
        let mut bytes = vec![0_u8; usize::try_from(page_size).unwrap()];
        bytes[..16].copy_from_slice(b"SQLite format 3\0");
        let encoded = if page_size == 65_536 {
            1_u16
        } else {
            u16::try_from(page_size).unwrap()
        };
        bytes[16..18].copy_from_slice(&encoded.to_be_bytes());
        fs::write(path, bytes).unwrap();
    }

    fn recovery_561_wal_header(page_size: u32, big_endian: bool, sequence: u32) -> [u8; 32] {
        let mut header = [0_u8; 32];
        let magic = if big_endian {
            0x377f_0683_u32
        } else {
            0x377f_0682_u32
        };
        header[..4].copy_from_slice(&magic.to_be_bytes());
        header[4..8].copy_from_slice(&3_007_000_u32.to_be_bytes());
        header[8..12].copy_from_slice(&page_size.to_be_bytes());
        header[12..16].copy_from_slice(&sequence.to_be_bytes());
        header[16..24].copy_from_slice(&[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        let sum = sqlite_wal_checksum(&header[..24], [0, 0], big_endian);
        header[24..28].copy_from_slice(&sum[0].to_be_bytes());
        header[28..32].copy_from_slice(&sum[1].to_be_bytes());
        header
    }

    #[test]
    fn recovery_561_accepts_only_zero_wal_to_valid_matching_header() {
        let root = tempfile::tempdir().unwrap();
        for big_endian in [false, true] {
            let db = root.path().join(format!("binding-{big_endian}.db"));
            recovery_561_main(&db, 4096);
            let wal = family_component_path(&db, "-wal");
            fs::write(&wal, []).unwrap();
            let before = recovery_family_witness(&db).unwrap();

            let header = recovery_561_wal_header(4096, big_endian, 17);
            fs::write(&wal, header).unwrap();
            let after = recovery_family_witness(&db).unwrap();
            let accepted =
                require_private_recovery_payload_compatible(&db, &before, &after).unwrap();
            let accepted = accepted.expect("zero-byte WAL must admit one valid bound header");
            assert_eq!(accepted.length, Some(WAL_HEADER_BYTES));
            verify_retained_component(&wal, &accepted).unwrap();

            let mut trailing = header.to_vec();
            trailing.push(0);
            fs::write(&wal, trailing).unwrap();
            let framed = recovery_family_witness(&db).unwrap();
            assert!(
                require_private_recovery_payload_compatible(&db, &before, &framed).is_err(),
                "a byte beyond the header is never frame-free recovery authority"
            );

            fs::write(&wal, []).unwrap();
            let empty_again = recovery_family_witness(&db).unwrap();
            let mut corrupt = header;
            corrupt[24] ^= 1;
            fs::write(&wal, corrupt).unwrap();
            let corrupt_after = recovery_family_witness(&db).unwrap();
            assert!(
                require_private_recovery_payload_compatible(&db, &empty_again, &corrupt_after)
                    .is_err(),
                "a malformed header must never be admitted"
            );
        }
    }

    #[test]
    fn recovery_561_rejects_header_reset_and_database_page_mismatch() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("reset.db");
        recovery_561_main(&db, 4096);
        let wal = family_component_path(&db, "-wal");
        fs::write(&wal, recovery_561_wal_header(4096, false, 1)).unwrap();
        let before = recovery_family_witness(&db).unwrap();
        fs::write(&wal, recovery_561_wal_header(4096, false, 2)).unwrap();
        let after = recovery_family_witness(&db).unwrap();
        assert!(require_private_recovery_payload_compatible(&db, &before, &after).is_err());

        fs::write(&wal, []).unwrap();
        let empty = recovery_family_witness(&db).unwrap();
        fs::write(&wal, recovery_561_wal_header(8192, false, 3)).unwrap();
        let mismatch = recovery_family_witness(&db).unwrap();
        assert!(require_private_recovery_payload_compatible(&db, &empty, &mismatch).is_err());
    }

    #[test]
    fn recovery_561_live_binding_copies_exact_header_without_touching_main() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("live.db");
        recovery_561_main(&db, 4096);
        let main_before = fs::read(&db).unwrap();
        let wal = family_component_path(&db, "-wal");
        fs::write(&wal, []).unwrap();
        let expected = recovery_family_witness(&db).unwrap();
        let expected_wal = component_for_suffix(&expected, "-wal").unwrap().clone();

        let retained = root.path().join("retained-wal");
        let header = recovery_561_wal_header(4096, true, 9);
        fs::write(&retained, header).unwrap();
        let metadata = fs::symlink_metadata(&retained).unwrap();
        let (length, sha256) = hash_regular_file(&retained, &metadata).unwrap();
        let witness = RawComponentWitness {
            suffix: "-wal".to_string(),
            present: true,
            length: Some(length),
            sha256: Some(sha256),
            unix_mode: expected_wal.unix_mode,
        };

        bind_live_wal_header(&db, &retained, &witness, &expected_wal).unwrap();
        assert_eq!(fs::read(&wal).unwrap(), header);
        assert_eq!(fs::read(&db).unwrap(), main_before);
        assert!(
            bind_live_wal_header(&db, &retained, &witness, &expected_wal).is_err(),
            "generation binding is single-use: a nonempty live WAL must refuse"
        );
    }

    #[test]
    fn recovery_561_bound_header_rollback_restores_exact_zero_byte_wal() {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("rollback.db");
        recovery_561_main(&db, 4096);
        let wal = family_component_path(&db, "-wal");
        fs::write(&wal, []).unwrap();
        let before = recovery_family_witness(&db).unwrap();
        let expected_empty = component_for_suffix(&before, "-wal").unwrap().clone();

        let retained = root.path().join("retained-wal");
        let header = recovery_561_wal_header(4096, false, 23);
        fs::write(&retained, header).unwrap();
        let metadata = fs::symlink_metadata(&retained).unwrap();
        let (length, sha256) = hash_regular_file(&retained, &metadata).unwrap();
        let bound = RawComponentWitness {
            suffix: "-wal".to_string(),
            present: true,
            length: Some(length),
            sha256: Some(sha256),
            unix_mode: expected_empty.unix_mode,
        };

        bind_live_wal_header(&db, &retained, &bound, &expected_empty).unwrap();
        rollback_bound_live_wal(&db, &bound, &expected_empty).unwrap();
        assert_eq!(fs::read(&wal).unwrap(), Vec::<u8>::new());
        assert_eq!(
            component_for_suffix(&recovery_family_witness(&db).unwrap(), "-wal").unwrap(),
            &expected_empty
        );

        fs::write(&wal, header).unwrap();
        let mut changed = header;
        changed[16] ^= 1;
        fs::write(&wal, changed).unwrap();
        assert!(
            rollback_bound_live_wal(&db, &bound, &expected_empty).is_err(),
            "rollback authority is bound to the exact rehearsed header"
        );
        assert_eq!(
            fs::read(&wal).unwrap(),
            changed,
            "a mismatched live WAL must be retained rather than truncated"
        );
    }

    /// GH #520: on Windows the engine keeps its WAL index in private memory,
    /// so a stock-SQLite index beside a header-only WAL (or no index at all)
    /// must never start automatic recovery, whose quarantine step cannot run
    /// there and would otherwise fail every command before it did any work.
    #[test]
    fn private_index_engine_never_needs_wal_index_recovery_gh520() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("beads.db");
        crate::franken_sync::wal_index::tests::write_stock_header_only_family(&db);
        // GH#443 admits commits too: stock's empty index is valid on both
        // platform models and must not trigger GH#555's recovery loop.
        assert!(!wal_index_needs_recovery_for_engine(&db, true).unwrap());
        assert!(!wal_index_needs_recovery_for_engine(&db, false).unwrap());
        assert!(!wal_index_needs_recovery(&db).unwrap());
        assert!(!engine_wal_index_needs_recovery(&db).unwrap());

        // Same split for a complete WAL whose index file is absent.
        let shm = family_component_path(&db, "-shm");
        fs::rename(&shm, temp.path().join("retained-shm")).unwrap();
        assert!(missing_wal_index_for_engine(&db, true).unwrap());
        assert!(!missing_wal_index_for_engine(&db, false).unwrap());
        assert!(wal_index_needs_recovery_for_engine(&db, true).unwrap());
        assert!(!wal_index_needs_recovery_for_engine(&db, false).unwrap());
        assert_eq!(
            missing_wal_index(&db).unwrap(),
            crate::franken_sync::wal_index::STARTUP_WAL_INDEX_RECOVERY
        );
        let missing_before = recovery_family_witness(&db).unwrap();
        assert_eq!(
            engine_wal_index_needs_recovery(&db).unwrap(),
            crate::franken_sync::wal_index::ENGINE_READS_ON_DISK_WAL_INDEX,
            "read admission must classify native recovery even without quarantine support"
        );
        assert_eq!(
            wal_index_needs_recovery(&db).unwrap(),
            crate::franken_sync::wal_index::STARTUP_WAL_INDEX_RECOVERY,
            "ordinary startup must retain its quarantine capability gate"
        );
        assert_eq!(recovery_family_witness(&db).unwrap(), missing_before);

        // An uninitialized index needs recovery only for an engine that reads
        // its bytes. Neither classifier may repair or replace that evidence.
        fs::write(&shm, vec![0_u8; 32_768]).unwrap();
        let stale_before = recovery_family_witness(&db).unwrap();
        assert!(wal_index_needs_recovery_for_engine(&db, true).unwrap());
        assert!(!wal_index_needs_recovery_for_engine(&db, false).unwrap());
        assert_eq!(
            engine_wal_index_needs_recovery(&db).unwrap(),
            crate::franken_sync::wal_index::ENGINE_READS_ON_DISK_WAL_INDEX
        );
        assert_eq!(
            wal_index_needs_recovery(&db).unwrap(),
            crate::franken_sync::wal_index::STARTUP_WAL_INDEX_RECOVERY
        );
        assert_eq!(recovery_family_witness(&db).unwrap(), stale_before);
        fs::rename(&shm, temp.path().join("retained-stale-shm")).unwrap();

        // GH #561: an existing zero-byte WAL plus a missing SHM is exactly
        // the 0.4.12 generation-binding case. It enters recovery on engines
        // that consume the on-disk index, while torn partial headers stay on
        // the dedicated quarantine path and Windows/private-index engines do
        // not recover an index they never read.
        fs::write(family_component_path(&db, "-wal"), []).unwrap();
        assert!(
            !missing_wal_index_for_engine(&db, true).unwrap(),
            "the still-pinned 0.4.10 lane must not be forced through headerless recovery"
        );
        assert!(
            missing_wal_index_for_engine_capability(&db, true, true).unwrap(),
            "the 0.4.12 headerless capability must enter generation-binding recovery"
        );
        assert!(
            !missing_wal_index_for_engine_capability(&db, false, true).unwrap(),
            "an engine that never consumes on-disk SHM still needs no index recovery"
        );
        for length in 1..WAL_HEADER_BYTES {
            fs::write(
                family_component_path(&db, "-wal"),
                vec![0_u8; usize::try_from(length).unwrap()],
            )
            .unwrap();
            assert!(
                !missing_wal_index_for_engine_capability(&db, true, true).unwrap(),
                "partial WAL length {length} must stay on torn-WAL handling"
            );
        }
    }

    /// A complete byte-witnessed run with the same receipt and directory
    /// layout as the recovery writer. No engine open is needed to exercise
    /// evidence retention; the private probe has identical protected bytes.
    fn make_run(root: &Path, name: &str, database_path: &str, receipts: &[&str]) -> PathBuf {
        make_run_with_scope(
            root,
            name,
            database_path,
            receipts,
            receipts.contains(&RECOVERY_SUPERSEDED_RECEIPT),
        )
    }

    fn make_run_with_scope(
        root: &Path,
        name: &str,
        database_path: &str,
        receipts: &[&str],
        index_only: bool,
    ) -> PathBuf {
        let run = root.join(name);
        let before = run.join("recovery-before");
        fs::create_dir_all(&before).unwrap();
        let database = Path::new(database_path);
        let mut raw = RawFamilyWitness {
            components: Vec::new(),
        };
        for suffix in std::iter::once("").chain(config::db_sidecar_suffixes().copied()) {
            let bytes: Option<&[u8]> = match suffix {
                "" => Some(b"retained"),
                "-wal" => Some(&[7; 32]),
                "-shm" => Some(&[8; 96]),
                _ => None,
            };
            raw.components.push(RawComponentWitness {
                suffix: suffix.to_string(),
                present: bytes.is_some(),
                length: bytes.map(|bytes| u64::try_from(bytes.len()).unwrap()),
                sha256: bytes.map(|bytes| hex_digest(Sha256::digest(bytes).as_slice())),
                unix_mode: None,
            });
            if let Some(bytes) = bytes {
                if !index_only || suffix == "-shm" {
                    fs::write(
                        backup_component_path(&before, database, suffix).unwrap(),
                        bytes,
                    )
                    .unwrap();
                }
                if !index_only {
                    let probe = run.join("recovery-probe");
                    fs::create_dir_all(&probe).unwrap();
                    fs::write(
                        backup_component_path(&probe, database, suffix).unwrap(),
                        bytes,
                    )
                    .unwrap();
                }
            }
        }
        let logical = serde_json::json!({
            "user_version": 17,
            "integrity_check": "ok",
            "schema_sha256": "a".repeat(64),
            "contents_sha256": "b".repeat(64),
            "tables": [],
        });
        for name in receipts {
            let prepared = *name == "recovery-prepared.json";
            let stage = match *name {
                "recovery-prepared.json" if index_only => "live-preflight",
                "recovery-prepared.json" => "private-recovery",
                "recovery-complete.json" => "complete",
                RECOVERY_SUPERSEDED_RECEIPT => "superseded",
                _ => "failed",
            };
            fs::write(
                run.join(name),
                serde_json::json!({
                    "schema_version": "br.doctor.schema_migration.recovery.v1",
                    "database_path": database_path,
                    "backup_path": before,
                    "backup_scope": if index_only { RECOVERY_BACKUP_WAL_INDEX_ONLY } else { RECOVERY_BACKUP_COMPLETE_FAMILY },
                    "stage": stage,
                    "raw_before": raw,
                    "raw_after": if prepared { serde_json::Value::Null } else { serde_json::to_value(&raw).unwrap() },
                    "logical_after": if prepared { serde_json::Value::Null } else { logical.clone() },
                    "error": null,
                }).to_string(),
            )
            .unwrap();
        }
        run
    }

    /// GH#545: a complete-family recovery's private rehearsal quarantines a
    /// #507-poisoned probe index into `recovery-probe/.br-wal-index-*`. A
    /// finished run holding exactly that finished quarantine is prunable; any
    /// other directory in the probe still keeps the run.
    #[test]
    fn recovery_retention_admits_the_probe_quarantine_of_a_finished_run_gh545() {
        use crate::franken_sync::wal_index::tests::write_quarantine_layout;

        let temp = TempDir::new().unwrap();
        let beads_dir = temp.path().join(".beads");
        let db_path = beads_dir.join("beads.db");
        let database = db_path.display().to_string();
        let root = migration_runs_root(&beads_dir);
        fs::create_dir_all(&root).unwrap();
        let now = Utc::now();
        let receipts = ["recovery-prepared.json", "recovery-complete.json"];
        let status = |run: &Path| recovery_run_status(run, run, &db_path).unwrap();
        let run = |counter| make_run(&root, &run_name(now, 30, counter), &database, &receipts);
        let probe = |run: &Path| run.join("recovery-probe");

        let plain = run(0);
        assert_eq!(status(&plain), Some(RecoveryRunStatus::Finished));

        // Older than the five runs below, which pruning always keeps.
        let quarantined = make_run(&root, &run_name(now, 40, 1), &database, &receipts);
        write_quarantine_layout(&probe(&quarantined), "probe", "beads.db", true);
        assert_eq!(status(&quarantined), Some(RecoveryRunStatus::Finished));

        let unfinished = run(2);
        write_quarantine_layout(&probe(&unfinished), "probe", "beads.db", false);
        assert_eq!(status(&unfinished), Some(RecoveryRunStatus::Retained));

        let two = run(3);
        write_quarantine_layout(&probe(&two), "a", "beads.db", true);
        write_quarantine_layout(&probe(&two), "b", "beads.db", true);
        assert_eq!(status(&two), Some(RecoveryRunStatus::Retained));

        let foreign = run(4);
        write_quarantine_layout(&probe(&foreign), "probe", "other.db", true);
        assert_eq!(status(&foreign), Some(RecoveryRunStatus::Retained));

        let stray = run(5);
        fs::create_dir(probe(&stray).join("stray")).unwrap();
        assert_eq!(status(&stray), Some(RecoveryRunStatus::Retained));

        // Pruning removes the finished quarantined run like any finished run.
        let pruned = prune_recovery_runs(&beads_dir, &db_path, &plain, now).unwrap();
        assert!(
            pruned
                .iter()
                .any(|path| path.ends_with(quarantined.file_name().unwrap())),
            "{pruned:?}"
        );
        assert!(!quarantined.exists());
        for kept in [&unfinished, &two, &foreign, &stray] {
            assert!(kept.exists(), "{}", kept.display());
        }
    }

    fn run_name(now: chrono::DateTime<Utc>, days_ago: i64, counter: u32) -> String {
        format!(
            "{}-4242-{counter}",
            (now - chrono::Duration::days(days_ago)).format("%Y%m%dT%H%M%S%.6fZ")
        )
    }

    #[test]
    fn recovery_run_names_carry_their_creation_time() {
        let run_id = allocate_run_id(TempDir::new().unwrap().path()).unwrap();
        let created = recovery_run_timestamp(&run_id).expect("allocate_run_id format parses");
        assert!((Utc::now() - created).num_seconds().abs() < 60, "{run_id}");
        assert!(recovery_run_timestamp("not-a-run").is_none());
        assert!(recovery_run_timestamp("20269999T000000.000000Z-1-0").is_none());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn recovery_retention_prunes_only_old_finished_runs_of_this_database() {
        let temp = TempDir::new().unwrap();
        let beads_dir = temp.path().join(".beads");
        let db_path = beads_dir.join("beads.db");
        let database = db_path.display().to_string();
        let root = migration_runs_root(&beads_dir);
        fs::create_dir_all(&root).unwrap();
        let now = Utc::now();
        let prepared = "recovery-prepared.json";
        let complete = "recovery-complete.json";

        let current = make_run(
            &root,
            &run_name(now, 0, 0),
            &database,
            &[prepared, complete],
        );
        // Newest first after the current run: three recent finished runs, then
        // an index-only run superseded by a complete backup.
        let recent: Vec<PathBuf> = (1..=3)
            .map(|day| {
                make_run(
                    &root,
                    &run_name(now, day, 0),
                    &database,
                    &[prepared, complete],
                )
            })
            .collect();
        let superseded_recent = make_run(
            &root,
            &run_name(now, 4, 0),
            &database,
            &[prepared, RECOVERY_SUPERSEDED_RECEIPT],
        );
        // Beyond the newest five but younger than seven days: kept.
        let young = make_run(
            &root,
            &run_name(now, 5, 0),
            &database,
            &[prepared, complete],
        );
        // Beyond the newest five and older than seven days: complete runs
        // are pruned. A superseded marker alone proves no finished successor.
        let old_finished: Vec<PathBuf> = (10..=12)
            .map(|day| {
                make_run(
                    &root,
                    &run_name(now, day, 0),
                    &database,
                    &[prepared, complete],
                )
            })
            .collect();
        let old_superseded = make_run(
            &root,
            &run_name(now, 13, 0),
            &database,
            &[prepared, RECOVERY_SUPERSEDED_RECEIPT],
        );
        // Evidence and foreign runs that no age may remove.
        let old_failed = make_run(
            &root,
            &run_name(now, 20, 0),
            &database,
            &[prepared, "recovery-failed.json"],
        );
        let old_in_progress = make_run(&root, &run_name(now, 21, 0), &database, &[prepared]);
        let old_other_database = make_run(
            &root,
            &run_name(now, 22, 0),
            "/elsewhere/.beads/beads.db",
            &[prepared, complete],
        );
        let old_migration = make_run(
            &root,
            &run_name(now, 23, 0),
            &database,
            &["prepared.json", "applied.json"],
        );
        let unreadable_receipt = root.join(run_name(now, 24, 0));
        fs::create_dir_all(&unreadable_receipt).unwrap();
        fs::write(unreadable_receipt.join(prepared), b"{ not json").unwrap();
        fs::write(unreadable_receipt.join(complete), b"{}").unwrap();
        let unnamed = make_run(&root, "operator-kept-run", &database, &[prepared, complete]);
        let original = make_run(
            &root,
            &run_name(now, 30, 0),
            &database,
            &[prepared, complete],
        );
        let interrupted = root.join(format!("{PRUNING_PREFIX}{}", run_name(now, 30, 0)));
        fs::rename(&original, &interrupted).unwrap();

        let mut pruned = prune_recovery_runs(&beads_dir, &db_path, &current, now).unwrap();
        pruned.sort();
        let mut expected: Vec<PathBuf> = old_finished.clone();
        expected.sort();
        assert_eq!(pruned, expected);
        for gone in old_finished.iter().chain([&interrupted]) {
            assert!(!gone.exists(), "{} must be removed", gone.display());
        }
        for kept in recent.iter().chain([
            &current,
            &superseded_recent,
            &young,
            &old_superseded,
            &old_failed,
            &old_in_progress,
            &old_other_database,
            &old_migration,
            &unreadable_receipt,
            &unnamed,
        ]) {
            assert!(kept.is_dir(), "{} must be kept", kept.display());
        }
        let leftovers: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(PRUNING_PREFIX))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        // Idempotent: nothing further qualifies.
        assert!(
            prune_recovery_runs(&beads_dir, &db_path, &current, now)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn recovery_retention_never_prunes_the_current_run_or_within_the_newest_five() {
        let temp = TempDir::new().unwrap();
        let beads_dir = temp.path().join(".beads");
        let db_path = beads_dir.join("beads.db");
        let database = db_path.display().to_string();
        let root = migration_runs_root(&beads_dir);
        fs::create_dir_all(&root).unwrap();
        let now = Utc::now();
        // Every run is old; only the count protects the newest five, and the
        // "current" run is protected even though it sorts last here.
        let runs: Vec<PathBuf> = (0..7)
            .map(|index| {
                make_run(
                    &root,
                    &run_name(now, 30 + index, 0),
                    &database,
                    &["recovery-prepared.json", "recovery-complete.json"],
                )
            })
            .collect();
        let current = runs.last().unwrap().clone();
        let pruned = prune_recovery_runs(&beads_dir, &db_path, &current, now).unwrap();
        assert_eq!(pruned, vec![runs[5].clone()]);
        for (index, run) in runs.iter().enumerate() {
            assert_eq!(run.is_dir(), index != 5, "run {index}");
        }

        // No runs root at all is not an error.
        let empty = TempDir::new().unwrap();
        assert!(
            prune_recovery_runs(empty.path(), &db_path, &current, now)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn recovery_retention_keeps_staged_runs_within_the_retained_window() {
        let now = Utc::now();
        // Newest, fifth-newest, current, young, too few newer runs, and the
        // positive control: an old staged run with five newer owned runs.
        for (count, staged_index, first_age, keep) in [
            (7, 0, 30, true),
            (7, 4, 30, true),
            (7, 6, 30, true),
            (7, 5, 0, true),
            (5, 3, 30, true),
            (7, 5, 30, false),
        ] {
            let temp = TempDir::new().unwrap();
            let beads_dir = temp.path().join(".beads");
            let db_path = beads_dir.join("beads.db");
            let database = db_path.display().to_string();
            let root = migration_runs_root(&beads_dir);
            let runs: Vec<PathBuf> = (0..count)
                .map(|index| {
                    make_run(
                        &root,
                        &run_name(now, first_age + index, 0),
                        &database,
                        &["recovery-prepared.json", "recovery-complete.json"],
                    )
                })
                .collect();
            let current = runs.last().unwrap();
            let original = &runs[staged_index];
            let staged = root.join(format!(
                "{PRUNING_PREFIX}{}",
                original.file_name().unwrap().to_string_lossy()
            ));
            fs::rename(original, &staged).unwrap();

            prune_recovery_runs(&beads_dir, &db_path, current, now).unwrap();

            assert_eq!(
                staged.is_dir(),
                keep,
                "count={count}, staged_index={staged_index}, first_age={first_age}"
            );
            for (index, run) in runs.iter().take(RECOVERY_RUNS_KEPT).enumerate() {
                if index != staged_index {
                    assert!(run.is_dir(), "newest run {index} must be retained");
                }
            }
            assert!(if original == current {
                staged.is_dir()
            } else {
                current.is_dir()
            });
        }
    }

    /// This regression deliberately uses only the original pruning API and
    /// fixture API, so its unchanged body also demonstrates the old deletion.
    #[test]
    fn recovery_retention_keeps_unproven_verdicts_and_foreign_staged_evidence() {
        let temp = TempDir::new().unwrap();
        let beads_dir = temp.path().join(".beads");
        let db_path = beads_dir.join("beads.db");
        let database = db_path.display().to_string();
        let root = migration_runs_root(&beads_dir);
        let now = Utc::now();
        let receipts = ["recovery-prepared.json", "recovery-complete.json"];
        let current = make_run(&root, &run_name(now, 0, 0), &database, &receipts);
        for day in 1..5 {
            make_run(&root, &run_name(now, day, 0), &database, &receipts);
        }
        let eligible = make_run(&root, &run_name(now, 10, 0), &database, &receipts);
        let mut kept = Vec::new();
        for (counter, marker) in [(0, ""), (1, "{\"stage\":"), (2, "{}")] {
            let run = make_run(&root, &run_name(now, 20, counter), &database, &receipts);
            fs::write(run.join("recovery-complete.json"), marker).unwrap();
            kept.push(run);
        }
        for (counter, owner, failed) in [
            (0, "/another/tracker/beads.db", false),
            (1, database.as_str(), true),
        ] {
            let original_name = run_name(now, 30, counter);
            let run = make_run(&root, &original_name, owner, &receipts);
            if failed {
                fs::write(
                    run.join("recovery-failed.json"),
                    b"retained failure evidence",
                )
                .unwrap();
            }
            let staged = root.join(format!("{PRUNING_PREFIX}{original_name}"));
            fs::rename(run, &staged).unwrap();
            kept.push(staged);
        }
        let empty_staged = root.join(format!("{PRUNING_PREFIX}{}", run_name(now, 40, 0)));
        fs::create_dir_all(&empty_staged).unwrap();
        kept.push(empty_staged);
        let retained: Vec<(PathBuf, Vec<u8>)> = kept
            .iter()
            .flat_map(|run| {
                [
                    "recovery-prepared.json",
                    "recovery-complete.json",
                    "recovery-failed.json",
                    "recovery-before/beads.db",
                ]
                .into_iter()
                .filter_map(|name| {
                    let path = run.join(name);
                    fs::read(&path).ok().map(|bytes| (path, bytes))
                })
            })
            .collect();

        let pruned = prune_recovery_runs(&beads_dir, &db_path, &current, now).unwrap();
        assert!(pruned.contains(&eligible));
        assert!(
            !eligible.exists(),
            "an old verified complete run must still be pruned"
        );
        let lost: Vec<_> = kept.iter().filter(|run| !run.is_dir()).collect();
        assert!(
            lost.is_empty(),
            "unproven or foreign recovery evidence was deleted: {lost:?}"
        );
        assert_eq!(pruned, vec![eligible]);
        for (path, bytes) in retained {
            assert_eq!(
                fs::read(&path).unwrap(),
                bytes,
                "{} must stay byte-identical",
                path.display()
            );
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn recovery_retention_requires_agreeing_receipts_and_intact_owned_payloads() {
        let temp = TempDir::new().unwrap();
        let beads_dir = temp.path().join(".beads");
        let db_path = beads_dir.join("beads.db");
        let database = db_path.display().to_string();
        let root = migration_runs_root(&beads_dir);
        let now = Utc::now();
        let receipts = ["recovery-prepared.json", "recovery-complete.json"];
        let current = make_run(&root, &run_name(now, 0, 0), &database, &receipts);
        for day in 1..5 {
            make_run(&root, &run_name(now, day, 0), &database, &receipts);
        }
        let mut eligible = Vec::new();
        for (counter, legacy) in [(0, false), (1, true)] {
            let run = make_run_with_scope(
                &root,
                &run_name(now, 10, counter),
                &database,
                &receipts,
                true,
            );
            if legacy {
                let path = run.join("recovery-prepared.json");
                let mut receipt: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                receipt["stage"] = "live-recovery".into();
                fs::write(path, receipt.to_string()).unwrap();
            }
            eligible.push(run);
        }
        let mut kept = Vec::new();
        for (counter, (field, value)) in [
            (
                "schema_version",
                serde_json::json!("br.doctor.schema_migration.recovery.v2"),
            ),
            ("stage", serde_json::json!("live-verification")),
            ("database_path", serde_json::json!("/another/beads.db")),
            ("backup_path", serde_json::json!("/another/recovery-before")),
            ("backup_scope", serde_json::json!("wal-index-only")),
            ("raw_before", serde_json::json!({"components": []})),
            ("raw_after", serde_json::Value::Null),
            ("logical_after", serde_json::Value::Null),
            ("error", serde_json::json!("verification failed")),
            ("failure_kind", serde_json::Value::Null),
            (
                "index_corruption",
                serde_json::json!({"integrity_check": "damaged"}),
            ),
            ("unreviewed", serde_json::json!(true)),
        ]
        .into_iter()
        .enumerate()
        {
            let run = make_run(
                &root,
                &run_name(now, 20, u32::try_from(counter).unwrap()),
                &database,
                &receipts,
            );
            let path = run.join("recovery-complete.json");
            let mut receipt: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            receipt[field] = value;
            fs::write(path, receipt.to_string()).unwrap();
            kept.push(run);
        }
        for (counter, relative, bytes) in [
            (0, "recovery-before/beads.db", "changed original backup"),
            (1, "recovery-probe/beads.db-wal", "changed private WAL"),
            (
                2,
                "recovery-before/operator-evidence",
                "unowned backup evidence",
            ),
            (
                3,
                "recovery-probe/operator-evidence",
                "unowned private evidence",
            ),
            (
                4,
                ".recovery-complete.json.write-interrupted.tmp",
                "unfinished publication",
            ),
            (5, "recovery-superseded.json", "contradictory verdict"),
        ] {
            let run = make_run(&root, &run_name(now, 30, counter), &database, &receipts);
            fs::write(run.join(relative), bytes).unwrap();
            kept.push(run);
        }
        let duplicate = make_run(&root, &run_name(now, 40, 0), &database, &receipts);
        let path = duplicate.join("recovery-complete.json");
        let marker = fs::read_to_string(&path).unwrap();
        fs::write(path, marker.replacen('{', "{\"stage\":\"failed\",", 1)).unwrap();
        kept.push(duplicate);
        let missing = make_run(&root, &run_name(now, 40, 1), &database, &receipts);
        let path = missing.join("recovery-prepared.json");
        let mut marker: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        marker.as_object_mut().unwrap().remove("raw_after");
        fs::write(path, marker.to_string()).unwrap();
        kept.push(missing);
        let damaged = make_run(&root, &run_name(now, 40, 2), &database, &receipts);
        let path = damaged.join("recovery-complete.json");
        let mut marker: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        marker["logical_after"]["integrity_check"] = "damaged rows".into();
        fs::write(path, marker.to_string()).unwrap();
        kept.push(damaged);

        let mut pruned = prune_recovery_runs(&beads_dir, &db_path, &current, now).unwrap();
        pruned.sort();
        eligible.sort();
        assert_eq!(
            pruned, eligible,
            "both current and exact legacy complete index-only runs still qualify"
        );
        for run in kept {
            assert!(
                run.is_dir(),
                "unproven evidence must remain: {}",
                run.display()
            );
        }
    }

    #[test]
    fn recovery_retention_preserves_staging_collisions_and_replaced_directories() {
        let temp = TempDir::new().unwrap();
        let beads_dir = temp.path().join(".beads");
        let db_path = beads_dir.join("beads.db");
        let database = db_path.display().to_string();
        let root = migration_runs_root(&beads_dir);
        let now = Utc::now();
        let receipts = ["recovery-prepared.json", "recovery-complete.json"];
        let current = make_run(&root, &run_name(now, 0, 0), &database, &receipts);
        for day in 1..5 {
            make_run(&root, &run_name(now, day, 0), &database, &receipts);
        }
        let name = run_name(now, 20, 0);
        let original = make_run(&root, &name, &database, &receipts);
        let collision = root.join(format!("{PRUNING_PREFIX}{name}"));
        fs::create_dir(&collision).unwrap();
        let collision_directory = open_recovery_pruning_entry(&collision, true)
            .unwrap()
            .unwrap();
        assert!(
            prune_recovery_runs(&beads_dir, &db_path, &current, now)
                .unwrap()
                .is_empty()
        );
        assert!(original.is_dir());
        assert!(
            recovery_pruning_entry_unchanged(&collision, &collision_directory, true).unwrap(),
            "an empty staging destination must not be overwritten"
        );

        let name = run_name(now, 30, 0);
        let replaced = make_run(&root, &name, &database, &receipts);
        let observed = open_recovery_pruning_entry(&replaced, true)
            .unwrap()
            .unwrap();
        let retained = temp.path().join("retained-previous-directory");
        fs::rename(&replaced, &retained).unwrap();
        make_run(&root, &name, &database, &receipts);
        assert!(!remove_verified_recovery_run(&replaced, &replaced, &db_path, &observed).unwrap());
        assert!(retained.is_dir());
        assert!(
            replaced.is_dir(),
            "a different directory generation must not inherit deletion authority"
        );

        let observed = open_recovery_pruning_entry(&replaced, true)
            .unwrap()
            .unwrap();
        fs::write(replaced.join("recovery-complete.json"), b"{}").unwrap();
        assert!(!remove_verified_recovery_run(&replaced, &replaced, &db_path, &observed).unwrap());
        assert!(
            replaced.is_dir(),
            "completion must be rechecked after discovery"
        );
    }

    #[test]
    fn recovery_retention_rejects_nested_unknown_duplicate_and_missing_proof() {
        let temp = TempDir::new().unwrap();
        let beads_dir = temp.path().join(".beads");
        let db_path = beads_dir.join("beads.db");
        let database = db_path.display().to_string();
        let root = migration_runs_root(&beads_dir);
        let now = Utc::now();
        let receipts = ["recovery-prepared.json", "recovery-complete.json"];
        let current = make_run(&root, &run_name(now, 0, 0), &database, &receipts);
        for day in 1..5 {
            make_run(&root, &run_name(now, day, 0), &database, &receipts);
        }
        let mut kept = Vec::new();
        for counter in 0..6 {
            let run = make_run(&root, &run_name(now, 20, counter), &database, &receipts);
            let path = run.join("recovery-complete.json");
            let mut marker: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            match counter {
                0 => marker["raw_before"]["unreviewed"] = true.into(),
                1 => marker["raw_after"]["components"][0]["unreviewed"] = true.into(),
                2 => {
                    marker["raw_after"]["components"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("unix_mode");
                }
                3 => marker["logical_after"]["unreviewed"] = true.into(),
                4 => {
                    marker["logical_after"]["tables"] = serde_json::json!([{
                        "name": "issues", "row_count": 1, "rows_sha256": "c".repeat(64), "unreviewed": true,
                    }]);
                }
                _ => {}
            }
            let mut bytes = marker.to_string();
            if counter == 5 {
                // Passing through Value first would collapse the contradiction
                // and accept the last integrity verdict, which is "ok".
                bytes = bytes.replacen(
                    "\"integrity_check\":\"ok\"",
                    "\"integrity_check\":\"damaged\",\"integrity_check\":\"ok\"",
                    1,
                );
            }
            fs::write(path, bytes).unwrap();
            kept.push(run);
        }
        assert!(
            prune_recovery_runs(&beads_dir, &db_path, &current, now)
                .unwrap()
                .is_empty()
        );
        for run in kept {
            assert!(
                run.is_dir(),
                "nested unproven evidence must remain: {}",
                run.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn recovery_retention_refuses_aliased_receipts_and_payloads() {
        let temp = TempDir::new().unwrap();
        let beads_dir = temp.path().join(".beads");
        let db_path = beads_dir.join("beads.db");
        let database = db_path.display().to_string();
        let root = migration_runs_root(&beads_dir);
        let now = Utc::now();
        let receipts = ["recovery-prepared.json", "recovery-complete.json"];
        let current = make_run(&root, &run_name(now, 0, 0), &database, &receipts);
        for day in 1..5 {
            make_run(&root, &run_name(now, day, 0), &database, &receipts);
        }
        let mut retained = Vec::new();
        for (counter, relative, hard_link) in [
            (0, "recovery-complete.json", false),
            (1, "recovery-before/beads.db", false),
            (2, "recovery-complete.json", true),
            (3, "recovery-before/beads.db", true),
        ] {
            let run = make_run(&root, &run_name(now, 20, counter), &database, &receipts);
            let path = run.join(relative);
            let outside = temp.path().join(format!("retained-alias-target-{counter}"));
            fs::rename(&path, &outside).unwrap();
            if hard_link {
                fs::hard_link(&outside, &path).unwrap();
            } else {
                std::os::unix::fs::symlink(&outside, &path).unwrap();
            }
            let bytes = fs::read(&outside).unwrap();
            retained.push((run, path, outside, bytes));
        }
        assert!(
            prune_recovery_runs(&beads_dir, &db_path, &current, now)
                .unwrap()
                .is_empty()
        );
        for (run, path, outside, bytes) in retained {
            assert!(
                run.is_dir(),
                "aliased evidence must remain: {}",
                run.display()
            );
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(fs::read(&outside).unwrap(), bytes);
        }
    }

    #[cfg(unix)]
    #[test]
    fn recovery_retention_ignores_symlinked_runs() {
        let temp = TempDir::new().unwrap();
        let beads_dir = temp.path().join(".beads");
        let db_path = beads_dir.join("beads.db");
        let database = db_path.display().to_string();
        let root = migration_runs_root(&beads_dir);
        fs::create_dir_all(&root).unwrap();
        let now = Utc::now();
        let outside = make_run(
            temp.path(),
            "outside-target",
            &database,
            &["recovery-prepared.json", "recovery-complete.json"],
        );
        for index in 0..6 {
            make_run(
                &root,
                &run_name(now, index, 0),
                &database,
                &["recovery-prepared.json", "recovery-complete.json"],
            );
        }
        let link = root.join(run_name(now, 40, 0));
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let current = root.join(run_name(now, 0, 0));
        prune_recovery_runs(&beads_dir, &db_path, &current, now).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(outside.join("recovery-before").join("beads.db").is_file());
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn exchange_preflight_accepts_real_exchange_without_touching_database() {
        let temp = TempDir::new().unwrap();
        let database = temp.path().join("beads.db");
        fs::write(&database, b"untouched database").unwrap();
        verify_migration_exchange_support(&database, exchange_database_paths).unwrap();
        assert_eq!(fs::read(&database).unwrap(), b"untouched database");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn exchange_preflight_refuses_successful_ordinary_rename_and_retains_probe() {
        let temp = TempDir::new().unwrap();
        let database = temp.path().join("beads.db");
        fs::write(&database, b"untouched database").unwrap();
        // Reproduce the shared mount's real failure: EXCHANGE reports success
        // while only moving one file over the other.
        let error = verify_migration_exchange_support(&database, |left, right| {
            fs::rename(left, right).map_err(BeadsError::Io)
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("filesystem exchange preflight failed")
        );
        assert!(error.to_string().contains("Probe retained"));
        assert_eq!(fs::read(&database).unwrap(), b"untouched database");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 2);
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn exchange_preflight_refuses_noop_success() {
        let temp = TempDir::new().unwrap();
        let database = temp.path().join("beads.db");
        fs::write(&database, b"untouched database").unwrap();
        let error = verify_migration_exchange_support(&database, |_, _| Ok(())).unwrap_err();
        assert!(error.to_string().contains("both locked file identities"));
        assert_eq!(fs::read(&database).unwrap(), b"untouched database");
    }

    #[test]
    fn ddl_token_fingerprint_ignores_comments_whitespace_parens_quotes_and_case() {
        let canonical = "CREATE TABLE \"labels\" (\n    -- who carries the label\n    issue_id TEXT \
                         NOT NULL,\n    label TEXT NOT NULL CHECK (label <> ''),\n    PRIMARY KEY \
                         (issue_id, label)\n)";
        let reserialized = "create table labels(issue_id text not null, label text not null check \
                            label <> '', primary key issue_id, label)";
        assert_eq!(
            ddl_token_fingerprint(canonical, false),
            ddl_token_fingerprint(reserialized, false)
        );
        assert_ne!(
            ddl_token_fingerprint(canonical, false),
            ddl_token_fingerprint(
                "CREATE TABLE labels (issue_id TEXT NOT NULL, label TEXT)",
                false
            ),
            "a real schema difference must still change the fingerprint"
        );
        assert_ne!(
            ddl_token_fingerprint("CHECK (status IN ('Open'))", false),
            ddl_token_fingerprint("CHECK (status IN ('open'))", false),
            "string literals keep their case"
        );
        assert_eq!(
            ddl_token_fingerprint("DEFAULT 'it''s' /* block\ncomment */ NOT NULL", false),
            "default 'it''s' not null"
        );
    }

    #[test]
    fn legacy_close_metadata_projection_allows_only_the_nullable_actor_column() {
        let source = "CREATE TABLE close_metadata (issue_id TEXT PRIMARY KEY, \
                      recorded_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP, \
                      FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE)";
        let expected = ddl_token_fingerprint(source, true);
        let quoted_expected = quoted_ddl_fingerprint(source);
        for candidate in [
            "CREATE TABLE close_metadata (issue_id TEXT PRIMARY KEY, \
             recorded_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP, closed_by TEXT, \
             FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE)",
            "CREATE TABLE close_metadata (issue_id TEXT PRIMARY KEY, \
             recorded_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP, \
             FOREIGN KEY (issue_id) REFERENCES issues(id) ON DELETE CASCADE, \
             \"closed_by\" TEXT /* historical actor stays unknown */)",
        ] {
            assert_eq!(
                legacy_close_metadata_schema_fingerprint(candidate, false).unwrap(),
                expected
            );
            assert_eq!(
                legacy_close_metadata_schema_fingerprint(candidate, true).unwrap(),
                quoted_expected
            );
        }
        for declaration in [
            "closed_by TEXT NOT NULL",
            "closed_by TEXT DEFAULT NULL",
            "closed_by TEXT DEFAULT 'importer'",
            "closed_by INTEGER",
            "closed_by TEXT CHECK (closed_by <> '')",
        ] {
            let candidate = format!("CREATE TABLE close_metadata (issue_id TEXT, {declaration})");
            for preserve_quoting in [false, true] {
                assert!(
                    legacy_close_metadata_schema_fingerprint(&candidate, preserve_quoting).is_err()
                );
            }
        }
        assert!(legacy_close_metadata_schema_fingerprint(source, false).is_err());
        assert!(legacy_close_metadata_schema_fingerprint(source, true).is_err());
        for changed in [
            source.replace("issue_id TEXT PRIMARY KEY", "issue_id TEXT"),
            source.replace("ON DELETE CASCADE", "ON DELETE RESTRICT"),
            source.replace("DEFAULT CURRENT_TIMESTAMP", "DEFAULT 'different'"),
        ] {
            let candidate = changed.replacen(
                "recorded_at DATETIME",
                "closed_by TEXT, recorded_at DATETIME",
                1,
            );
            assert_ne!(
                legacy_close_metadata_schema_fingerprint(&candidate, false).unwrap(),
                expected,
                "the reviewed actor addition must not hide another DDL change"
            );
            assert_ne!(
                legacy_close_metadata_schema_fingerprint(&candidate, true).unwrap(),
                quoted_expected,
                "quotation-aware projection must retain every original declaration"
            );
        }
    }

    #[test]
    fn comment_revision_schema_projection_accepts_only_one_nullable_text_column() {
        let source =
            "CREATE TABLE comments (id INTEGER PRIMARY KEY AUTOINCREMENT, text TEXT NOT NULL)";
        for candidate in [
            "CREATE TABLE comments (id INTEGER PRIMARY KEY AUTOINCREMENT, text TEXT NOT NULL, revision TEXT)",
            "CREATE TABLE comments (id INTEGER PRIMARY KEY AUTOINCREMENT, \"revision\" TEXT, text TEXT NOT NULL)",
        ] {
            assert_eq!(
                legacy_comment_revision_schema_fingerprint(candidate, false).unwrap(),
                ddl_token_fingerprint(source, true),
            );
            assert_eq!(
                legacy_comment_revision_schema_fingerprint(candidate, true).unwrap(),
                quoted_ddl_fingerprint(source),
            );
        }
        for declaration in [
            "revision TEXT NOT NULL",
            "revision TEXT DEFAULT NULL",
            "revision TEXT DEFAULT 'invented'",
            "revision INTEGER",
            "revision TEXT CHECK (revision <> '')",
            "revision TEXT, revision TEXT",
        ] {
            let candidate =
                format!("CREATE TABLE comments (id INTEGER PRIMARY KEY, {declaration})");
            for preserve_quoting in [false, true] {
                assert!(
                    legacy_comment_revision_schema_fingerprint(&candidate, preserve_quoting)
                        .is_err(),
                    "accepted unreviewed addition: {declaration}",
                );
            }
        }
        assert!(legacy_comment_revision_schema_fingerprint(source, true).is_err());
    }

    #[test]
    fn legacy_schema_fingerprint_keeps_operator_grouping_and_compound_identifiers() {
        for (before, changed) in [
            (
                "CREATE TABLE operator(a, b, c, CHECK(a * (b + c) > 0))",
                "CREATE TABLE operator(a, b, c, CHECK(a * b + c > 0))",
            ),
            (
                "CREATE TABLE operator(\"a b\" TEXT)",
                "CREATE TABLE operator(a b TEXT)",
            ),
            (
                "CREATE TABLE operator(\"null\", CHECK(\"null\" IS NULL))",
                "CREATE TABLE operator(\"null\", CHECK(null IS NULL))",
            ),
            (
                "CREATE TABLE operator(\"1\", CHECK(\"1\" > 0))",
                "CREATE TABLE operator(\"1\", CHECK(1 > 0))",
            ),
            (
                "CREATE TABLE operator(\"current_timestamp\", CHECK(\"current_timestamp\" IS NULL))",
                "CREATE TABLE operator(\"current_timestamp\", CHECK(current_timestamp IS NULL))",
            ),
            (
                "CREATE TABLE operator(a, CHECK(\"ALLOWED\" = 'ALLOWED'))",
                "CREATE TABLE operator(a, CHECK(\"allowed\" = 'ALLOWED'))",
            ),
        ] {
            assert_eq!(
                ddl_token_fingerprint(before, false),
                ddl_token_fingerprint(changed, false),
                "control: the inherited layout fingerprint misses this distinction"
            );
            assert_ne!(
                ddl_token_fingerprint(before, true),
                ddl_token_fingerprint(changed, true),
                "the new conversion must bind the actual operator schema"
            );
        }
        assert_eq!(
            ddl_token_fingerprint("CREATE TABLE \"operator\" (\"a b\" TEXT)", true),
            ddl_token_fingerprint("create table operator ([a b] text)", true),
            "equivalent quoting and keyword case can still be reserialized"
        );
    }

    #[test]
    fn quoted_schema_fingerprint_keeps_double_quoted_string_fallback_distinct() {
        let quoted = "CREATE VIEW operator_view AS SELECT \"missing\" AS value";
        for changed in [
            "CREATE VIEW operator_view AS SELECT missing AS value",
            "CREATE VIEW operator_view AS SELECT `missing` AS value",
            "CREATE VIEW operator_view AS SELECT [missing] AS value",
        ] {
            for preserve_grouping in [false, true] {
                assert_eq!(
                    ddl_token_fingerprint(quoted, preserve_grouping),
                    ddl_token_fingerprint(changed, preserve_grouping),
                    "negative control: historical profiles collapse this semantic distinction"
                );
            }
            assert_ne!(
                quoted_ddl_fingerprint(quoted),
                quoted_ddl_fingerprint(changed)
            );
        }
        assert_eq!(
            quoted_ddl_fingerprint(quoted),
            quoted_ddl_fingerprint(
                "create view operator_view AS /* preserve the token */ SELECT \"missing\" as value;"
            ),
            "irrelevant whitespace, keyword case and comments remain harmless"
        );
        for changed in [
            "CREATE VIEW operator_view AS SELECT \"Missing\" AS value",
            "CREATE VIEW operator_view AS SELECT 'missing' AS value",
            "CREATE VIEW operator_view AS SELECT \"mis\"\"sing\" AS value",
        ] {
            assert_ne!(
                quoted_ddl_fingerprint(quoted),
                quoted_ddl_fingerprint(changed)
            );
        }
    }

    #[test]
    fn recovery_532_classifies_only_typed_live_opener_contention() {
        use fsqlite_error::FrankenError;
        let busy_errors = [
            BeadsError::Database(FrankenError::Busy),
            BeadsError::Database(FrankenError::BusyRecovery),
            BeadsError::Database(FrankenError::DatabaseLocked {
                path: PathBuf::from("beads.db"),
            }),
            BeadsError::DatabaseLocked {
                path: PathBuf::from("beads.db"),
            },
            BeadsError::WithContext {
                context: "opening the live family".to_string(),
                source: Box::new(BeadsError::Database(FrankenError::BusyRecovery)),
            },
            BeadsError::WithContext {
                context: "opening the live family".to_string(),
                source: Box::new(FrankenError::Busy),
            },
        ];
        for error in &busy_errors {
            assert_eq!(
                RecoveryFailureKind::for_error("live-recovery", error),
                RecoveryFailureKind::TransientContention,
            );
            for stage in [
                "private-recovery",
                "live-preflight",
                "live-verification",
                "reinstate-index",
            ] {
                assert_eq!(
                    RecoveryFailureKind::for_error(stage, error),
                    RecoveryFailureKind::FailClosed,
                    "{stage}: {error}",
                );
            }
        }
        for error in [
            BeadsError::Database(FrankenError::DatabaseCorrupt {
                detail: "database is busy (recovery in progress)".to_string(),
            }),
            BeadsError::Database(FrankenError::BusySnapshot {
                conflicting_pages: "1".to_string(),
            }),
            BeadsError::Io(std::io::Error::from(std::io::ErrorKind::WouldBlock)),
            BeadsError::internal("database is busy (recovery in progress)"),
            BeadsError::SyncConflict {
                message: "busy".to_string(),
            },
            BeadsError::CommittedStateUnwitnessed {
                operation: "recovery".to_string(),
                source: Box::new(FrankenError::BusyRecovery),
            },
            BeadsError::WithContext {
                context: "recovery".to_string(),
                source: Box::new(BeadsError::CommittedArtifactFailure {
                    operation: "recovery".to_string(),
                    primary_path: PathBuf::from("beads.db"),
                    artifact_path: PathBuf::from("receipt.json"),
                    source: Box::new(FrankenError::Busy),
                }),
            },
        ] {
            assert_eq!(
                RecoveryFailureKind::for_error("live-recovery", &error),
                RecoveryFailureKind::FailClosed,
            );
        }
    }

    #[test]
    fn recovery_532_legacy_and_unknown_receipts_are_narrowly_classified() {
        let mut receipt = serde_json::json!({
            "schema_version": "br.doctor.schema_migration.recovery.v1",
            "backup_scope": "wal-index-only",
            "backup_path": "retained",
            "stage": "live-recovery",
            "raw_before": {"components": []},
            "raw_after": null,
            "logical_after": null,
            "error": "Database error: database is busy (recovery in progress)",
        });
        let transient = |value: &serde_json::Value| {
            serde_json::from_value::<PriorRecoveryFailure>(value.clone())
                .expect("parse receipt")
                .is_transient_contention()
        };
        assert!(
            transient(&receipt),
            "the exact 0.7.4 receipt must not latch"
        );
        receipt["error"] = "Database error: database is busy".into();
        assert!(transient(&receipt));
        for error in [
            "Database error: database is busy (recovery in progress); corrupt WAL",
            "Database error: database disk image is malformed: busy",
            "database is busy (recovery in progress)",
        ] {
            receipt["error"] = error.into();
            assert!(!transient(&receipt));
        }
        receipt["error"] = "Database error: database is busy (recovery in progress)".into();
        for kind in [
            serde_json::json!("fail-closed"),
            serde_json::json!("future-kind"),
            serde_json::Value::Null,
            serde_json::json!(true),
            serde_json::json!({"retryable": true}),
        ] {
            receipt["failure_kind"] = kind;
            assert!(
                !transient(&receipt),
                "unknown classification must keep the latch"
            );
        }
        receipt["failure_kind"] = "transient-contention".into();
        assert!(transient(&receipt));
        for stage in [
            "private-recovery",
            "live-preflight",
            "live-verification",
            "reinstate-index",
        ] {
            receipt["stage"] = stage.into();
            assert!(!transient(&receipt), "{stage} is not a live open");
            receipt.as_object_mut().unwrap().remove("failure_kind");
            assert!(
                !transient(&receipt),
                "legacy {stage} must also remain blocked"
            );
            receipt["failure_kind"] = "transient-contention".into();
        }
    }

    #[test]
    fn recovery_532_legacy_post_open_and_incomplete_receipts_stay_blocked() {
        let receipt = serde_json::json!({
            "schema_version": "br.doctor.schema_migration.recovery.v1",
            "backup_scope": "wal-index-only",
            "backup_path": "retained",
            "stage": "live-recovery",
            "raw_before": {"components": []},
            "raw_after": null,
            "logical_after": null,
            "error": "Database error: database is busy (recovery in progress)",
        });
        let transient = |value: &serde_json::Value| {
            serde_json::from_value::<PriorRecoveryFailure>(value.clone())
                .expect("parse receipt")
                .is_transient_contention()
        };
        for scope in ["wal-index-only", "complete-family"] {
            let mut valid = receipt.clone();
            valid["backup_scope"] = scope.into();
            for classified in [false, true] {
                if classified {
                    valid["failure_kind"] = "transient-contention".into();
                }
                assert!(transient(&valid), "the emitted pre-open shape is retryable");
                for field in [
                    "schema_version",
                    "backup_scope",
                    "raw_after",
                    "logical_after",
                ] {
                    let mut incomplete = valid.clone();
                    incomplete.as_object_mut().unwrap().remove(field);
                    assert!(
                        !transient(&incomplete),
                        "missing {field} must remain blocked"
                    );
                }
                for (field, value) in [
                    ("schema_version", serde_json::json!("future-recovery.v2")),
                    ("backup_scope", serde_json::json!("unknown-scope")),
                    ("raw_after", serde_json::json!({"components": []})),
                    (
                        "logical_after",
                        serde_json::json!({"integrity_check": "busy"}),
                    ),
                    (
                        "index_corruption",
                        serde_json::json!({"integrity_check": "damaged"}),
                    ),
                ] {
                    let mut after_open = valid.clone();
                    after_open[field] = value;
                    assert!(!transient(&after_open), "{field} must retain the latch");
                }
            }
        }
    }

    #[test]
    fn recovery_532_scanner_retains_evidence_and_finds_real_failure_after_busy() {
        let temp = TempDir::new().expect("tempdir");
        let db = temp.path().join("beads.db");
        fs::write(&db, b"witnessed original bytes").unwrap();
        let raw = recovery_family_witness(&db).unwrap();
        let root = migration_runs_root(temp.path());
        let busy_run = root.join("busy");
        fs::create_dir_all(busy_run.join("recovery-before")).unwrap();
        let backup = busy_run.join("recovery-before/beads.db-shm");
        fs::write(&backup, b"retained index evidence").unwrap();
        let mut receipt = serde_json::json!({
            "schema_version": "br.doctor.schema_migration.recovery.v1",
            "backup_scope": "wal-index-only",
            "backup_path": busy_run.join("recovery-before"),
            "stage": "live-recovery",
            "raw_before": raw,
            "raw_after": null,
            "logical_after": null,
            "error": "Database error: database is busy (recovery in progress)",
            "failure_kind": "transient-contention",
        });
        let busy_path = busy_run.join("recovery-failed.json");
        write_json_new(&busy_path, &receipt).unwrap();
        let retained = fs::read(&busy_path).unwrap();
        for _ in 0..3 {
            assert!(prior_failed_recovery(temp.path(), &raw).unwrap().is_none());
            assert_eq!(fs::read(&busy_path).unwrap(), retained);
            assert_eq!(fs::read(&backup).unwrap(), b"retained index evidence");
        }
        let failed_run = root.join("genuine-failure");
        fs::create_dir_all(&failed_run).unwrap();
        receipt["failure_kind"] = "fail-closed".into();
        receipt["error"] = "protected database component changed".into();
        write_json_new(&failed_run.join("recovery-failed.json"), &receipt).unwrap();
        let prior = prior_failed_recovery(temp.path(), &raw).unwrap().unwrap();
        assert_eq!(
            prior.error.as_deref(),
            Some("protected database component changed")
        );
        assert_eq!(fs::read(&busy_path).unwrap(), retained);
        fs::write(&db, b"different original bytes").unwrap();
        assert!(
            prior_failed_recovery(temp.path(), &recovery_family_witness(&db).unwrap())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn recovery_532_private_close_contention_is_fail_closed_before_live_install() {
        let (_temp, migration) = reviewed_source_migration_context("beads.db", 17);
        truncate_fixture_wal(&migration.db_path);
        let before = recovery_family_witness(&migration.db_path).unwrap();
        let mut stage = "live-preflight".to_string();
        crate::franken_sync::tests::FAIL_NEXT_CLOSE.with(|fault| fault.set(true));
        let result = recover_existing_family(
            &migration.db_path,
            Some(&migration.write_authority),
            Some(&mut stage),
        );
        let unconsumed =
            crate::franken_sync::tests::FAIL_NEXT_CLOSE.with(|fault| fault.replace(false));
        assert!(
            !unconsumed,
            "the injected error must occur during close, after open"
        );
        let error = result.unwrap_err();
        let BeadsError::WithContext { context, source } = &error else {
            panic!("private close failure must retain its rehearsal evidence: {error}");
        };
        assert!(context.contains("private index rehearsal retained at"));
        assert!(matches!(
            source.downcast_ref::<BeadsError>(),
            Some(BeadsError::Database(
                fsqlite_error::FrankenError::BusyRecovery
            ))
        ));
        assert_eq!(stage, "private-recovery");
        assert_eq!(
            RecoveryFailureKind::for_error(&stage, &error),
            RecoveryFailureKind::FailClosed
        );
        assert_eq!(recovery_family_witness(&migration.db_path).unwrap(), before);
        require_recovery_payload_unchanged(
            &before,
            &recovery_family_witness(&migration.db_path).unwrap(),
        )
        .unwrap();
    }

    /// beads_rust-891u: the from==to maintenance-only plan attests the
    /// `VACUUM INTO` candidate with `logical_witnesses_match_except_integrity`,
    /// so the schema witness must survive the engine re-serializing every
    /// table's DDL text.
    #[test]
    fn schema_witness_survives_vacuum_into_reserialization() {
        let temp = TempDir::new().expect("tempdir");
        let db_path = temp.path().join("beads.db");
        drop(crate::storage::SqliteStorage::open(&db_path).expect("create the full br schema"));
        let source = logical_witness(&db_path).expect("source witness");

        let candidate_path = temp.path().join("candidate.db");
        let source_conn =
            Connection::open(db_path.to_string_lossy().into_owned()).expect("open source");
        let escaped = candidate_path.to_string_lossy().replace('\'', "''");
        source_conn
            .execute(&format!("VACUUM INTO '{escaped}'"))
            .expect("vacuum into candidate");
        close_connection(source_conn).expect("close source");
        let candidate = logical_witness(&candidate_path).expect("candidate witness");

        assert_eq!(candidate.tables, source.tables);
        assert_eq!(candidate.contents_sha256, source.contents_sha256);
        assert_eq!(
            candidate.schema_sha256,
            source.schema_sha256,
            "VACUUM INTO re-serialized DDL must hash identically (fsqlite {})",
            option_env!("BR_FSQLITE_VERSION").unwrap_or("unknown")
        );
        assert!(logical_witnesses_match_except_integrity(
            &source, &candidate
        ));
    }

    #[test]
    fn plan_token_binds_logical_state_not_sqlite_file_layout() {
        let mut logical = LogicalDatabaseWitness {
            user_version: 14,
            integrity_check: "ok".to_string(),
            schema_sha256: "schema".to_string(),
            contents_sha256: "contents".to_string(),
            tables: Vec::new(),
        };
        let forecast = MigrationForecast {
            from_version: 14,
            to_version: 15,
            content_hash_rows_rebuilt: 0,
            gate_result_history_created: true,
            prerequisites_column_added: false,
            gate_reporter_columns_added: false,
            comment_revisions_added: false,
            dependency_type_key_added: false,
            legacy_v15_conversion: None,
            legacy_v4_conversion: None,
            content_hash_refresh_profile: None,
            schema19_runtime_upgrade: None,
            schema19_preservation: None,
            application_id: None,
            post_migration_maintenance: true,
        };
        let first = compute_plan_token("db", &logical, &forecast).unwrap();
        assert_eq!(
            first,
            compute_plan_token("db", &logical, &forecast).unwrap(),
            "a repeated logical observation must be stable even when SQLite checkpoints or \
             retires sidecars between CLI processes"
        );
        logical.contents_sha256 = "changed".to_string();
        assert_ne!(
            first,
            compute_plan_token("db", &logical, &forecast).unwrap(),
            "any logical content change must stale the token"
        );
        logical.contents_sha256 = "contents".to_string();
        assert_ne!(
            first,
            compute_plan_token("different-db", &logical, &forecast).unwrap(),
            "the absolute database route remains token-bound"
        );
    }

    #[test]
    fn application_id_plan_binding_preserves_historical_receipt_serialization() {
        let historical = r#"{"from_version":14,"to_version":19,"content_hash_rows_rebuilt":0,"gate_result_history_created":true,"post_migration_maintenance":true}"#;
        let mut forecast: MigrationForecast = serde_json::from_str(historical).unwrap();
        assert_eq!(forecast.application_id, None);
        assert_eq!(serde_json::to_string(&forecast).unwrap(), historical);
        let logical = LogicalDatabaseWitness {
            user_version: 14,
            integrity_check: "ok".to_owned(),
            schema_sha256: "unchanged-schema".to_owned(),
            contents_sha256: "unchanged-rows".to_owned(),
            tables: Vec::new(),
        };
        let historical_token = compute_plan_token("db", &logical, &forecast).unwrap();
        let mut tokens = std::collections::BTreeSet::new();
        for application_id in [0, 123_456_789, 987_654_321, i64::from(i32::MAX)] {
            forecast.application_id = Some(application_id);
            let token = compute_plan_token("db", &logical, &forecast).unwrap();
            assert_ne!(token, historical_token);
            assert!(
                tokens.insert(token),
                "header-only changes must stale the plan"
            );
            let encoded = serde_json::to_string(&forecast).unwrap();
            let restored: MigrationForecast = serde_json::from_str(&encoded).unwrap();
            assert_eq!(restored, forecast);
        }
        forecast.application_id = None;
        assert_eq!(serde_json::to_string(&forecast).unwrap(), historical);
        assert_eq!(
            compute_plan_token("db", &logical, &forecast).unwrap(),
            historical_token,
            "already-installed historical receipts keep their original token"
        );
    }

    #[test]
    fn schema19_preservation_profile_keeps_historical_receipt_tokens_and_binds_new_proofs() {
        let historical = r#"{"from_version":19,"to_version":19,"content_hash_rows_rebuilt":0,"gate_result_history_created":false,"schema19_runtime_upgrade":{"jsonl_row_receipts_created":true,"closed_by_column_added":true},"post_migration_maintenance":true}"#;
        let mut forecast: MigrationForecast = serde_json::from_str(historical).unwrap();
        assert_eq!(serde_json::to_string(&forecast).unwrap(), historical);
        validate_schema19_preservation_profile(&forecast).unwrap();
        let logical = LogicalDatabaseWitness {
            user_version: 19,
            integrity_check: "ok".to_owned(),
            schema_sha256: "same-schema".to_owned(),
            contents_sha256: "same-visible-values".to_owned(),
            tables: Vec::new(),
        };
        let historical_token = compute_plan_token("db", &logical, &forecast).unwrap();
        forecast.schema19_preservation = Some(Schema19PreservationProfile {
            profile: SCHEMA19_PRESERVATION_PROFILE.to_owned(),
            source_sha256: "a".repeat(64),
        });
        validate_schema19_preservation_profile(&forecast).unwrap();
        let current_token = compute_plan_token("db", &logical, &forecast).unwrap();
        assert_ne!(historical_token, current_token);
        for profile in [
            LEGACY_SCHEMA19_PRESERVATION_PROFILE,
            PREVIOUS_SCHEMA19_PRESERVATION_PROFILE,
        ] {
            let mut legacy_profile = forecast.clone();
            legacy_profile
                .schema19_preservation
                .as_mut()
                .unwrap()
                .profile = profile.to_owned();
            validate_schema19_preservation_profile(&legacy_profile).unwrap();
            let serialized = serde_json::to_string(&legacy_profile).unwrap();
            let restored: MigrationForecast = serde_json::from_str(&serialized).unwrap();
            assert_eq!(serde_json::to_string(&restored).unwrap(), serialized);
            assert_ne!(
                compute_plan_token("db", &logical, &legacy_profile).unwrap(),
                current_token,
                "quotation-aware plans must not reuse a historical profile's token"
            );
        }
        let mut changed = forecast.clone();
        changed
            .schema19_preservation
            .as_mut()
            .unwrap()
            .source_sha256 = "b".repeat(64);
        assert_ne!(
            current_token,
            compute_plan_token("db", &logical, &changed).unwrap(),
            "a preservation-only change must invalidate the token"
        );
        for (profile, digest) in [
            ("unreviewed-profile", "a".repeat(64)),
            (SCHEMA19_PRESERVATION_PROFILE, "not-a-digest".to_owned()),
        ] {
            changed.schema19_preservation = Some(Schema19PreservationProfile {
                profile: profile.to_owned(),
                source_sha256: digest,
            });
            assert!(validate_schema19_preservation_profile(&changed).is_err());
        }
        forecast.schema19_runtime_upgrade = None;
        assert!(validate_schema19_preservation_profile(&forecast).is_err());
    }

    #[test]
    fn schema19_quote_profile_keeps_frozen_v1_and_v2_schema_digests() {
        let sql = "CREATE VIEW operator_view AS SELECT \"missing\" AS value";
        let mut proof = ReviewedStatePreservation {
            application_id: 0,
            tables: Vec::new(),
            schema: vec![ReviewedSchemaObjectPreservation {
                object_type: "view".to_owned(),
                name: "operator_view".to_owned(),
                table: "operator_view".to_owned(),
                fingerprint: ddl_token_fingerprint(sql, true),
                quoted_fingerprint: quoted_ddl_fingerprint(sql),
            }],
            added_empty_sequences: Vec::new(),
            close_metadata_column_added: false,
            gate_reporter_columns_added: false,
            comment_revisions_added: false,
        };
        let historical = [
            (
                LEGACY_SCHEMA19_PRESERVATION_PROFILE,
                "0ac4b89febf8f8452cd6af085fdb23d915920e81717b174312e63824499595c3",
            ),
            (
                PREVIOUS_SCHEMA19_PRESERVATION_PROFILE,
                "d3bc53a571d49c88a389d300009c24bf3ea045f974b733fccf7008e47e1954d3",
            ),
        ];
        for (profile, digest) in historical {
            assert_eq!(
                schema19_preservation_digest(&proof, profile).unwrap(),
                digest
            );
        }
        let current = schema19_preservation_digest(&proof, SCHEMA19_PRESERVATION_PROFILE).unwrap();
        proof.schema[0].quoted_fingerprint =
            quoted_ddl_fingerprint("CREATE VIEW operator_view AS SELECT missing AS value");
        for (profile, digest) in historical {
            assert_eq!(
                schema19_preservation_digest(&proof, profile).unwrap(),
                digest,
                "historical profiles keep their original encoding"
            );
        }
        assert_ne!(
            schema19_preservation_digest(&proof, SCHEMA19_PRESERVATION_PROFILE).unwrap(),
            current,
            "new plans bind the quotation distinction in their source proof"
        );
    }

    #[test]
    fn comment_revision_forecast_preserves_schema20_receipts_and_requires_explicit_addition() {
        let historical = r#"{"from_version":19,"to_version":20,"content_hash_rows_rebuilt":0,"gate_result_history_created":false,"gate_reporter_columns_added":true,"schema19_preservation":{"profile":"schema19-layout-preservation-v3","source_sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"post_migration_maintenance":true}"#;
        let old: MigrationForecast = serde_json::from_str(historical).unwrap();
        assert_eq!(serde_json::to_string(&old).unwrap(), historical);
        validate_schema19_preservation_profile(&old).unwrap();
        for from in [19, 20] {
            let mut current = old.clone();
            current.from_version = from;
            current.to_version = 21;
            current.gate_reporter_columns_added = from == 19;
            assert!(validate_schema19_preservation_profile(&current).is_err());
            current.comment_revisions_added = true;
            validate_schema19_preservation_profile(&current).unwrap();
            let encoded = serde_json::to_string(&current).unwrap();
            let restored: MigrationForecast = serde_json::from_str(&encoded).unwrap();
            assert_eq!(restored, current);
            current.gate_reporter_columns_added = !current.gate_reporter_columns_added;
            assert!(validate_schema19_preservation_profile(&current).is_err());
        }
        let mut invented_old = old;
        invented_old.comment_revisions_added = true;
        assert!(validate_schema19_preservation_profile(&invented_old).is_err());
    }

    #[test]
    fn constant_time_text_comparison_covers_length_and_content() {
        assert!(constant_time_text_eq("abc", "abc"));
        assert!(!constant_time_text_eq("abc", "abd"));
        assert!(!constant_time_text_eq("abc", "ab"));
        assert!(!constant_time_text_eq("", "x"));
    }

    #[test]
    fn stable_raw_comparison_explicitly_classifies_present_shm_as_volatile() {
        let component = |suffix: &str, sha256: &str| RawComponentWitness {
            suffix: suffix.to_string(),
            present: true,
            length: Some(4096),
            sha256: Some(sha256.repeat(64)),
            unix_mode: None,
        };
        let absent = |suffix: &str| RawComponentWitness {
            suffix: suffix.to_string(),
            present: false,
            length: None,
            sha256: None,
            unix_mode: None,
        };
        let before_probe = RawFamilyWitness {
            components: vec![
                component("", "a"),
                absent("-wal"),
                component("-shm", "b"),
                absent("-journal"),
            ],
        };
        let after_probe = RawFamilyWitness {
            components: vec![
                component("", "a"),
                absent("-wal"),
                component("-shm", "c"),
                absent("-journal"),
            ],
        };
        assert_ne!(
            before_probe, after_probe,
            "the exact pre-open witness must still record the shm bytes that were restored"
        );
        assert!(
            stable_raw_eq(&before_probe, &after_probe),
            "post-open validation must explicitly exclude only the volatile shm component"
        );
    }

    #[test]
    fn live_index_install_ignores_only_namespace_coordination_sidecars() {
        assert_eq!(
            NAMESPACE_COORDINATION_SUFFIXES.as_slice(),
            config::FSQLITE_NAMESPACE_SIDECAR_SUFFIXES
        );
        let component = |suffix: &str, sha256: &str| RawComponentWitness {
            suffix: suffix.to_string(),
            present: true,
            length: Some(4096),
            sha256: Some(sha256.repeat(64)),
            unix_mode: Some(0o644),
        };
        let absent = |suffix: &str| RawComponentWitness {
            suffix: suffix.to_string(),
            present: false,
            length: None,
            sha256: None,
            unix_mode: None,
        };
        let family = |main: &str, wal: &str, namespace_present: bool| RawFamilyWitness {
            components: vec![
                component("", main),
                component("-wal", wal),
                component("-shm", "c"),
                absent("-journal"),
                if namespace_present {
                    component("-fsqlite-ns-gate", "d")
                } else {
                    absent("-fsqlite-ns-gate")
                },
                if namespace_present {
                    component("-fsqlite-ns-use", "e")
                } else {
                    absent("-fsqlite-ns-use")
                },
            ],
        };
        let expected = family("a", "b", false);

        assert!(
            family_matches_outside_namespace_coordination(&expected, &family("a", "b", true)),
            "sidecars created by taking the engine exclusion are not a family change"
        );
        assert!(
            !family_matches_outside_namespace_coordination(&expected, &family("f", "b", true)),
            "a main-file change must still be detected while the sidecars appear"
        );
        assert!(
            !family_matches_outside_namespace_coordination(&expected, &family("a", "f", true)),
            "a WAL change must still be detected while the sidecars appear"
        );
        let mut journal_appeared = family("a", "b", true);
        journal_appeared.components[3] = component("-journal", "f");
        assert!(
            !family_matches_outside_namespace_coordination(&expected, &journal_appeared),
            "every other sidecar is still compared"
        );
    }

    #[test]
    fn index_entries_without_table_rows_are_recognized() {
        // GH #523 review: these diagnostics can mean a row was lost from its
        // table, which an index rebuild would silently accept.
        for lost in [
            "database disk image is malformed: index `idx_comments_issue` contains stale rowid \
             5 with no matching table row",
            "database disk image is malformed: index `idx_events_issue` contains 7 entries but \
             table `events` requires exactly 6",
            "*** in database main ***\nindex `i` contains 12 entries but table `t` requires \
             exactly 3",
        ] {
            assert!(
                integrity_reports_index_entries_without_table_rows(lost),
                "{lost}"
            );
        }
        // An index missing entries, or structural index damage, is safe to rebuild.
        for index_only in [
            "database disk image is malformed: table `issues` rowid 30 is missing from index \
             `idx_issues_updated_at`",
            "database disk image is malformed: index `i` contains 5 entries but table `t` \
             requires exactly 6",
            "database disk image is malformed: index idx_issues_updated_at root: page 210 \
             freeblocks invalid",
            "wrong # of entries in index idx_issues_updated_at",
            "ok",
        ] {
            assert!(
                !integrity_reports_index_entries_without_table_rows(index_only),
                "{index_only}"
            );
        }
    }

    #[test]
    fn integrity_classification_allows_only_known_page_layout_artifacts() {
        assert!(integrity_check_is_clean("ok"));
        assert!(!integrity_check_is_repairable("ok"));
        assert!(integrity_check_is_repairable(
            "database disk image is malformed: page 54 is never used"
        ));
        assert!(integrity_check_is_repairable(
            "*** in database main ***\nrow 3 missing from index idx_issues_ready"
        ));
        assert!(!integrity_check_is_repairable(
            "database disk image is malformed: btree page 12 cell 4"
        ));
        assert!(!integrity_check_is_repairable(
            "page 54 is never used\nforeign key constraint failed"
        ));
    }

    #[test]
    fn run_id_validation_refuses_path_traversal() {
        for invalid in ["", ".", "..", "../run", "a/b", "a\\b"] {
            assert!(validate_run_id(invalid).is_err(), "{invalid:?}");
        }
        assert!(validate_run_id("20260727T120000.000000Z-1-0").is_ok());
    }

    fn reviewed_v14_migration_context_with_database_name(
        database_name: &str,
    ) -> (TempDir, MigrationContext) {
        reviewed_source_migration_context(database_name, 14)
    }

    pub(super) fn reviewed_source_migration_context(
        database_name: &str,
        version: u32,
    ) -> (TempDir, MigrationContext) {
        assert!(matches!(version, 13 | 14 | 17 | 18 | 20));
        let temp = TempDir::new().expect("tempdir");
        let beads_dir = temp.path().join(".beads");
        fs::create_dir(&beads_dir).expect("create beads dir");
        let db_path = beads_dir.join(database_name);
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).expect("open db");
        let mut source_schema = crate::storage::schema::SCHEMA_SQL.to_owned();
        if version < 19 {
            source_schema = source_schema.replace(
                "PRIMARY KEY (issue_id, depends_on_id, type)",
                "PRIMARY KEY (issue_id, depends_on_id)",
            );
        }
        if version < 20 {
            source_schema = source_schema.replace(
                "        assignee_at_report TEXT,\n        override_reason TEXT,\n",
                "",
            );
        }
        source_schema = source_schema.replace("        revision TEXT,\n", "");
        if version < 18 {
            source_schema =
                source_schema.replace("        prerequisites TEXT NOT NULL DEFAULT '',\n", "");
        }
        crate::storage::schema::execute_batch(&conn, &source_schema)
            .expect("create pre-v18 schema");
        if version >= 20 {
            // This runtime table is installed separately from SCHEMA_SQL.
            // A schema-20 source must already contain its canonical layout.
            conn.execute(
                "CREATE TABLE jsonl_row_receipts (issue_id TEXT PRIMARY KEY, row_hash TEXT NOT NULL)",
            )
            .expect("create schema-20 row receipts");
        }
        conn.execute(
            "INSERT INTO issues (
                id, title, status, priority, issue_type, created_at, updated_at
             ) VALUES (
                'bd-schema-rehearsal', 'Schema rehearsal', 'open', 2, 'task',
                '2026-07-27T12:00:00Z', '2026-07-27T12:00:00Z'
             )",
        )
        .expect("seed issue");
        if version < 15 {
            conn.execute("DROP TABLE gate_result_history")
                .expect("restore pre-v15 shape");
        }
        if version == 13 {
            for table in [
                "capacity_exemption_history",
                "capacity_exemptions",
                "capacity_occupancy",
            ] {
                conn.execute(&format!("DROP TABLE {table}"))
                    .expect("restore synthetic v13 shape");
            }
            crate::storage::schema::execute_batch(
                &conn,
                r"
                UPDATE issues SET content_hash='pre-v14-hash';
                INSERT INTO dirty_issues (rowid, issue_id, marked_at)
                    VALUES (71, 'bd-schema-rehearsal', '2026-07-01T00:00:00Z');
                INSERT INTO export_hashes (rowid, issue_id, content_hash, exported_at)
                    VALUES (83, 'bd-schema-rehearsal', 'previous-export', '2026-06-01T00:00:00Z');
            ",
            )
            .expect("seed durable v13 bookkeeping");
        }
        conn.execute(&format!("PRAGMA user_version = {version}"))
            .expect("stamp matching source version");
        close_connection(conn).expect("close fixture");

        let authority = Arc::new(
            crate::sync::blocking_database_family_write_lock_with_timeout(
                &beads_dir,
                &db_path,
                Some(1000),
            )
            .expect("acquire test authority"),
        );
        (
            temp,
            MigrationContext {
                beads_dir,
                db_path,
                write_authority: authority,
            },
        )
    }

    fn reviewed_v14_migration_context() -> (TempDir, MigrationContext) {
        reviewed_v14_migration_context_with_database_name("beads.db")
    }

    #[test]
    fn schema20_comment_revision_upgrade_preserves_identity_and_supports_guarded_undo() {
        let (_temp, migration) = reviewed_source_migration_context("beads.db", 20);
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute(
            "INSERT INTO comments (id, issue_id, author, text, created_at) VALUES \
             (1203, 'bd-schema-rehearsal', 'original-author', 'original body', '2026-07-27T12:00:00Z')",
        )
        .unwrap();
        conn.execute("UPDATE sqlite_sequence SET seq=9000 WHERE name='comments'")
            .unwrap();
        conn.execute(
            "INSERT INTO jsonl_row_receipts (rowid, issue_id, row_hash) VALUES \
             (43, 'bd-schema-rehearsal', 'retained-import-receipt')",
        )
        .unwrap();
        assert!(reviewed_schema20_runtime_compatible(&conn));
        close_connection(conn).unwrap();
        let original = logical_witness(&migration.db_path).unwrap();
        let plan = build_plan(&migration.db_path).unwrap();
        let forecast = plan.forecast.as_ref().unwrap();
        assert_eq!((forecast.from_version, forecast.to_version), (20, 21));
        assert!(forecast.comment_revisions_added);
        assert!(!forecast.gate_reporter_columns_added);
        assert!(forecast.schema19_preservation.is_some());
        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan.plan_token.unwrap(),
                json: false,
            },
            &migration,
        )
        .unwrap();
        let conn = open_read_only(&migration.db_path).unwrap();
        let comment = conn
            .query_row(
                "SELECT rowid, id, author, text, created_at, revision FROM comments WHERE id=1203",
            )
            .unwrap();
        assert_eq!(comment.get(0).and_then(SqliteValue::as_integer), Some(1203));
        assert_eq!(comment.get(1).and_then(SqliteValue::as_integer), Some(1203));
        assert_eq!(
            comment.get(2).and_then(SqliteValue::as_text),
            Some("original-author")
        );
        assert_eq!(
            comment.get(3).and_then(SqliteValue::as_text),
            Some("original body")
        );
        assert_eq!(
            comment.get(4).and_then(SqliteValue::as_text),
            Some("2026-07-27T12:00:00Z")
        );
        assert_eq!(comment.get(5), Some(&SqliteValue::Null));
        assert_eq!(
            query_count(
                &conn,
                "SELECT seq FROM sqlite_sequence WHERE name='comments'"
            )
            .unwrap(),
            9000,
        );
        let receipt = conn
            .query_row("SELECT rowid, issue_id, row_hash FROM jsonl_row_receipts")
            .unwrap();
        assert_eq!(receipt.get(0).and_then(SqliteValue::as_integer), Some(43));
        assert_eq!(
            receipt.get(1).and_then(SqliteValue::as_text),
            Some("bd-schema-rehearsal")
        );
        assert_eq!(
            receipt.get(2).and_then(SqliteValue::as_text),
            Some("retained-import-receipt")
        );
        close_connection(conn).unwrap();
        let run = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let applied: AppliedMigrationReceipt = read_json(&run.join("applied.json")).unwrap();
        assert!(applied.effects.comment_revisions_added);
        execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id: applied.run_id,
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .unwrap();
        assert_eq!(logical_witness(&migration.db_path).unwrap(), original);
    }

    #[test]
    fn observational_plan_preserves_original_family_and_original_path_token() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let before = crate::storage::sqlite::database_family_snapshot(&migration.db_path).unwrap();
        let raw_before = raw_family_witness(&migration.db_path).unwrap();
        let plan = build_observational_plan(&migration.db_path).unwrap();
        assert_eq!(
            crate::storage::sqlite::database_family_snapshot(&migration.db_path).unwrap(),
            before,
            "planning must not touch original WAL/SHM or engine namespace files"
        );
        assert_eq!(plan.database_path, migration.db_path.display().to_string());
        assert_eq!(plan.raw_witness, raw_before);
        let expected = build_plan(&migration.db_path).unwrap();
        assert_eq!(plan.plan_token, expected.plan_token);
        assert_eq!(plan.forecast, expected.forecast);
        assert_eq!(plan.logical_witness, expected.logical_witness);
        assert!(!migration_runs_root(&migration.beads_dir).exists());
    }

    #[test]
    fn observational_plan_refusal_preserves_original_family() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("CREATE INDEX operator_dependency ON dependencies(created_by)")
            .unwrap();
        close_connection(conn).unwrap();
        let before = crate::storage::sqlite::database_family_snapshot(&migration.db_path).unwrap();
        let error = build_observational_plan(&migration.db_path).unwrap_err();
        assert!(error.to_string().contains("core table dependencies"));
        assert_eq!(
            crate::storage::sqlite::database_family_snapshot(&migration.db_path).unwrap(),
            before
        );
        assert!(!migration_runs_root(&migration.beads_dir).exists());
    }

    fn preservation_fixture() -> (TempDir, PathBuf, MigrationForecast) {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("preservation.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        crate::storage::schema::execute_batch(&conn, r"
            CREATE TABLE issues (id TEXT PRIMARY KEY, content_hash TEXT, title TEXT);
            INSERT INTO issues (rowid, id, content_hash, title) VALUES (61, 'bd-1', 'old-hash', 'retain');
            CREATE TABLE dirty_issues (issue_id TEXT, marked_at TEXT);
            INSERT INTO dirty_issues VALUES ('bd-1', 'old-time');
            CREATE TABLE export_hashes (issue_id TEXT, content_hash TEXT);
            INSERT INTO export_hashes VALUES ('bd-1', 'old-hash');
            CREATE TABLE config (key TEXT, value);
            INSERT INTO config (rowid, key, value) VALUES (8, 'editor', 'old'), (19, 'editor', 'current');
            CREATE TABLE metadata (key TEXT, value);
            INSERT INTO metadata (rowid, key, value) VALUES (9, 'cursor', X'00FF'), (20, 'cursor', 'current');
            CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT, payload);
            INSERT INTO events VALUES (50, X'00FF');
            CREATE TABLE comments (id INTEGER PRIMARY KEY, body);
            INSERT INTO comments VALUES (81, 'original comment');
            CREATE TABLE labels (issue_id TEXT, label TEXT);
            INSERT INTO labels VALUES ('bd-1', 'database-only');
            CREATE TABLE dependencies (issue_id TEXT, depends_on_id TEXT, type TEXT, metadata);
            INSERT INTO dependencies (rowid, issue_id, depends_on_id, type, metadata)
                VALUES (92, 'bd-1', 'bd-2', 'blocks', X'ABCD');
            CREATE TABLE operator_notes (key TEXT, payload);
            INSERT INTO operator_notes (rowid, key, payload) VALUES (105, 'opaque', X'ABCD');
            CREATE UNIQUE INDEX operator_key ON operator_notes(key);
            CREATE TABLE operator_without_rowid (key TEXT PRIMARY KEY, payload) WITHOUT ROWID;
            INSERT INTO operator_without_rowid VALUES ('retain', X'ABCD');
            PRAGMA user_version = 14;
        ").unwrap();
        close_connection(conn).unwrap();
        let forecast = MigrationForecast {
            from_version: 14,
            to_version: 19,
            content_hash_rows_rebuilt: 0,
            gate_result_history_created: true,
            prerequisites_column_added: true,
            gate_reporter_columns_added: false,
            comment_revisions_added: false,
            dependency_type_key_added: true,
            legacy_v15_conversion: None,
            legacy_v4_conversion: None,
            content_hash_refresh_profile: None,
            schema19_runtime_upgrade: None,
            schema19_preservation: None,
            application_id: None,
            post_migration_maintenance: false,
        };
        (temp, db_path, forecast)
    }

    #[test]
    fn reviewed_preservation_refuses_duplicate_sequence_authority() {
        for (name, sequence) in [("events", 900), ("events", 50), ("EVENTS", 900)] {
            let (_temp, db_path, forecast) = preservation_fixture();
            let proof = capture_reviewed_state_preservation(&db_path, &forecast).unwrap();
            let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
            conn.execute_with_params(
                "INSERT INTO sqlite_sequence (name, seq) VALUES (?1, ?2)",
                &[name.into(), sequence.into()],
            )
            .unwrap();
            close_connection(conn).unwrap();
            let original = fs::read(&db_path).unwrap();

            for encoding in [
                PreservationTextEncoding::LegacyLossyUtf8,
                PreservationTextEncoding::ExactBytes,
            ] {
                let error = capture_reviewed_state_preservation_with_text_encoding(
                    &db_path, &forecast, encoding,
                )
                .unwrap_err();
                assert!(
                    error.to_string().contains("duplicate sequence names"),
                    "{name}: {error}"
                );
            }
            for candidate in [false, true] {
                let error = verify_reviewed_state_preservation(&db_path, proof.as_ref(), candidate)
                    .unwrap_err();
                assert!(
                    error.to_string().contains("duplicate sequence names"),
                    "{name}: {error}"
                );
            }
            assert_eq!(fs::read(&db_path).unwrap(), original);
        }
    }

    #[test]
    fn duplicate_sequence_row_order_changes_allocation_but_not_multiset_witnesses() {
        let mut observations = Vec::new();
        for (first, second) in [(100, 200), (200, 100)] {
            let (_temp, db_path, forecast) = preservation_fixture();
            let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
            conn.execute_with_params(
                "UPDATE sqlite_sequence SET seq = ?1 WHERE name = 'events'",
                &[first.into()],
            )
            .unwrap();
            conn.execute_with_params(
                "INSERT INTO sqlite_sequence (name, seq) VALUES ('events', ?1)",
                &[second.into()],
            )
            .unwrap();
            close_connection(conn).unwrap();

            let error = capture_reviewed_state_preservation(&db_path, &forecast).unwrap_err();
            assert!(error.to_string().contains("duplicate sequence names"));
            let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
            let rows = conn
                .query("SELECT name, seq FROM sqlite_sequence ORDER BY rowid")
                .unwrap()
                .into_iter()
                .map(|row| row.values().to_vec())
                .collect::<Vec<_>>();
            let historical = legacy_rows_projection("sqlite_sequence", false, &rows).unwrap();
            let exact = reviewed_rows_projection("sqlite_sequence", false, &rows).unwrap();
            conn.execute("INSERT INTO events (payload) VALUES ('allocation probe')")
                .unwrap();
            let allocated = conn
                .query_row("SELECT MAX(id) FROM events")
                .unwrap()
                .get(0)
                .and_then(SqliteValue::as_integer)
                .unwrap();
            close_connection(conn).unwrap();
            observations.push((rows, historical, exact, allocated));
        }

        assert_ne!(observations[0].0, observations[1].0);
        assert_eq!(observations[0].1, observations[1].1);
        assert_eq!(observations[0].2, observations[1].2);
        assert_ne!(
            observations[0].3, observations[1].3,
            "equal rowid-free witnesses must not authorize a sequence-order-dependent upgrade"
        );
    }

    #[test]
    fn reviewed_preservation_keeps_unique_sequence_receipt_projections() {
        let (_temp, db_path, forecast) = preservation_fixture();
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("INSERT INTO sqlite_sequence (name, seq) VALUES ('operator_reserved', 901)")
            .unwrap();
        let rows = conn
            .query("SELECT name, seq FROM sqlite_sequence ORDER BY rowid")
            .unwrap()
            .into_iter()
            .map(|row| row.values().to_vec())
            .collect::<Vec<_>>();
        let historical = legacy_rows_projection("sqlite_sequence", false, &rows).unwrap();
        let exact = reviewed_rows_projection("sqlite_sequence", false, &rows).unwrap();
        close_connection(conn).unwrap();
        let proof = capture_reviewed_state_preservation(&db_path, &forecast).unwrap();

        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("UPDATE sqlite_sequence SET rowid = rowid + 100")
            .unwrap();
        assert_eq!(
            legacy_table_projection(&conn, "sqlite_sequence", false, false, false, false).unwrap(),
            historical,
            "historical receipts must retain their rowid-free sequence serialization"
        );
        assert_eq!(
            reviewed_table_projection(
                &conn,
                "sqlite_sequence",
                &["name".to_owned(), "seq".to_owned()],
                &[],
                PreservationTextEncoding::ExactBytes,
            )
            .unwrap(),
            exact,
            "unique sequence names need no new preservation profile"
        );
        close_connection(conn).unwrap();
        for candidate in [false, true] {
            verify_reviewed_state_preservation(&db_path, proof.as_ref(), candidate).unwrap();
        }
    }

    #[test]
    fn reviewed_preservation_rejects_database_only_value_and_rowid_loss() {
        for (table, sql, only_rowid_changed) in [
            ("config", "UPDATE config SET rowid=81 WHERE rowid=8", true),
            (
                "metadata",
                "UPDATE metadata SET rowid=82 WHERE rowid=9",
                true,
            ),
            ("issues", "UPDATE issues SET rowid=90 WHERE rowid=61", true),
            ("events", "UPDATE events SET payload='00FF'", false),
            ("comments", "DELETE FROM comments", false),
            ("labels", "DELETE FROM labels", false),
            (
                "dependencies",
                "UPDATE dependencies SET metadata='ABCD'",
                false,
            ),
            (
                "operator_notes",
                "UPDATE operator_notes SET rowid=210 WHERE rowid=105",
                true,
            ),
            (
                "operator_without_rowid",
                "UPDATE operator_without_rowid SET payload='ABCD'",
                false,
            ),
            (
                "sqlite_sequence",
                "UPDATE sqlite_sequence SET seq=1 WHERE name='events'",
                false,
            ),
        ] {
            let (_temp, db_path, forecast) = preservation_fixture();
            let proof = capture_reviewed_state_preservation(&db_path, &forecast).unwrap();
            let logical_before = logical_witness(&db_path).unwrap();
            let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
            conn.execute(sql).unwrap();
            close_connection(conn).unwrap();
            if only_rowid_changed {
                assert_eq!(
                    logical_before,
                    logical_witness(&db_path).unwrap(),
                    "the persisted multiset witness alone misses hidden rowid changes"
                );
            }
            let error =
                verify_reviewed_state_preservation(&db_path, proof.as_ref(), true).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("table {table} changed")),
                "{sql}: {error}"
            );
        }
    }

    #[test]
    fn reviewed_preservation_rejects_application_id_drift_with_identical_rows() {
        let (_temp, db_path, mut forecast) = preservation_fixture();
        let original = 123_456_789;
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute(&format!("PRAGMA application_id = {original}"))
            .unwrap();
        close_connection(conn).unwrap();
        forecast.application_id = Some(original);
        let proof = capture_reviewed_state_preservation(&db_path, &forecast).unwrap();
        let logical = logical_witness(&db_path).unwrap();
        verify_reviewed_profile(&db_path, &forecast, true).unwrap();
        verify_reviewed_state_preservation(&db_path, proof.as_ref(), true).unwrap();

        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("PRAGMA application_id = 987654321").unwrap();
        close_connection(conn).unwrap();
        assert_eq!(logical_witness(&db_path).unwrap(), logical);
        for candidate in [false, true] {
            let error = verify_reviewed_state_preservation(&db_path, proof.as_ref(), candidate)
                .unwrap_err();
            assert!(
                error.to_string().contains("application_id changed"),
                "{error}"
            );
            let error = verify_reviewed_profile(&db_path, &forecast, !candidate).unwrap_err();
            assert!(
                error.to_string().contains("application_id changed"),
                "{error}"
            );
        }

        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute(&format!("PRAGMA application_id = {original}"))
            .unwrap();
        close_connection(conn).unwrap();
        verify_reviewed_profile(&db_path, &forecast, false).unwrap();
        verify_reviewed_state_preservation(&db_path, proof.as_ref(), true).unwrap();
    }

    #[test]
    fn reviewed_text_projection_distinguishes_raw_bytes_and_keeps_legacy_encoding() {
        let left = SqliteValue::Text(fsqlite_types::SmallText::from_bytes(&[0x80]));
        let right = SqliteValue::Text(fsqlite_types::SmallText::from_bytes(&[0x81]));
        assert_eq!(left.as_text(), right.as_text());
        assert_ne!(left, right, "SQLite TEXT retains the original byte payload");
        let mut legacy_left = Vec::new();
        let mut legacy_right = Vec::new();
        encode_sqlite_value(&mut legacy_left, &left);
        encode_sqlite_value(&mut legacy_right, &right);
        assert_eq!(
            legacy_left,
            vec![3, 3, 0, 0, 0, 0, 0, 0, 0, 0xef, 0xbf, 0xbd]
        );
        assert_eq!(
            legacy_left, legacy_right,
            "persisted v1 encoding stays unchanged"
        );
        let mut exact_left = Vec::new();
        let mut exact_right = Vec::new();
        encode_preserved_sqlite_value(&mut exact_left, &left);
        encode_preserved_sqlite_value(&mut exact_right, &right);
        assert_eq!(exact_left, vec![3, 1, 0, 0, 0, 0, 0, 0, 0, 0x80]);
        assert_ne!(exact_left, exact_right);
        let left_rows = vec![vec![left]];
        let right_rows = vec![vec![right]];
        assert_eq!(
            legacy_rows_projection("opaque", false, &left_rows).unwrap(),
            legacy_rows_projection("opaque", false, &right_rows).unwrap()
        );
        assert_ne!(
            reviewed_rows_projection("opaque", false, &left_rows).unwrap(),
            reviewed_rows_projection("opaque", false, &right_rows).unwrap()
        );
        for value in [
            SqliteValue::from(""),
            SqliteValue::from("valid UTF-8 café\0tail"),
            SqliteValue::Null,
            SqliteValue::Integer(17),
            SqliteValue::Float(1.25),
            SqliteValue::Blob(vec![0x80].into()),
        ] {
            let rows = vec![vec![value]];
            assert_eq!(
                reviewed_rows_projection("control", false, &rows).unwrap(),
                legacy_rows_projection("control", false, &rows).unwrap()
            );
        }
        assert_ne!(
            reviewed_rows_projection("opaque", false, &left_rows).unwrap(),
            reviewed_rows_projection(
                "opaque",
                false,
                &[vec![SqliteValue::Blob(vec![0x80].into())]],
            )
            .unwrap(),
            "TEXT and BLOB with the same bytes remain different storage values"
        );
    }

    #[test]
    fn reviewed_preservation_detects_distinct_invalid_utf8_text_values() {
        for (table, column) in [("config", "value"), ("operator_notes", "payload")] {
            let (_temp, db, forecast) = preservation_fixture();
            let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
            conn.execute(&format!("UPDATE {table} SET {column}=CAST(X'80' AS TEXT)"))
                .unwrap();
            close_connection(conn).unwrap();
            let expected = capture_reviewed_state_preservation(&db, &forecast).unwrap();
            let logical_before = logical_witness(&db).unwrap();
            verify_reviewed_state_preservation(&db, expected.as_ref(), true).unwrap();
            let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
            conn.execute(&format!("UPDATE {table} SET {column}=CAST(X'81' AS TEXT)"))
                .unwrap();
            close_connection(conn).unwrap();
            assert_eq!(
                logical_witness(&db).unwrap(),
                logical_before,
                "negative control: the historical logical witness misses this byte change"
            );
            let error = verify_reviewed_state_preservation(&db, expected.as_ref(), true)
                .expect_err("raw TEXT changes must not pass exact preservation");
            assert!(
                error
                    .to_string()
                    .contains(&format!("table {table} changed"))
            );
        }
    }

    #[test]
    fn schema19_plan_refuses_missing_or_malformed_runtime_history_without_changes() {
        for drift in [
            "DROP TABLE gate_result_history",
            "ALTER TABLE gate_result_history ADD COLUMN operator_evidence BLOB",
            "DROP INDEX idx_gate_result_history_scope; \
             CREATE INDEX idx_gate_result_history_scope ON gate_result_history(provider)",
            "DROP TABLE gate_results",
            "DROP TABLE capacity_exemption_history",
        ] {
            let temp = TempDir::new().unwrap();
            let db = temp.path().join("beads.db");
            let fixture = include_bytes!(
                "../../../../tests/fixtures/schema_migration/schema19_v076_release.db.gz"
            );
            let mut released = Vec::new();
            flate2::read::GzDecoder::new(&fixture[..])
                .read_to_end(&mut released)
                .unwrap();
            fs::write(&db, released).unwrap();
            let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
            crate::storage::schema::execute_batch(&conn, drift).unwrap();
            assert!(
                attest_reviewed_migration_source_core_tables(&conn).is_ok(),
                "negative control: core admission alone does not inspect {drift}"
            );
            close_connection(conn).unwrap();
            let before = raw_family_witness(&db).unwrap();

            let error = build_observational_plan(&db)
                .expect_err("an unsupported history layout must not receive a migration token");
            assert!(
                error.to_string().contains("runtime layout"),
                "{drift}: {error}"
            );
            assert_eq!(raw_family_witness(&db).unwrap(), before, "{drift}");
        }
    }

    #[test]
    fn historical_schema19_destination_is_receipt_compatible_without_runtime_admission() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("historical-destination.db");
        let fixture = include_bytes!(
            "../../../../tests/fixtures/schema_migration/schema19_v076_release.db.gz"
        );
        let mut released = Vec::new();
        flate2::read::GzDecoder::new(&fixture[..])
            .read_to_end(&mut released)
            .unwrap();
        fs::write(&db, released).unwrap();
        assert!(!reviewed_target_shape_is_canonical(&db, 19).unwrap());

        let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
        let upgrade = reviewed_runtime_schema_upgrade(&conn).unwrap().unwrap();
        conn.execute("BEGIN IMMEDIATE").unwrap();
        apply_reviewed_runtime_schema_upgrade_in_transaction(&conn, upgrade).unwrap();
        conn.execute("COMMIT").unwrap();
        assert_eq!(query_user_version(&conn).unwrap(), 19);
        close_connection(conn).unwrap();

        assert!(
            reviewed_target_shape_is_canonical(&db, 19).unwrap(),
            "an installed historical receipt must remain eligible for guarded recovery"
        );
        assert!(
            !current_runtime_shape_is_canonical(&db).unwrap(),
            "historical receipt compatibility never admits schema19 to the current runtime"
        );
        assert!(
            !reviewed_target_shape_is_canonical(&db, 20).unwrap(),
            "old gate history cannot satisfy a schema20 destination"
        );

        let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
        conn.execute("PRAGMA user_version = 20").unwrap();
        close_connection(conn).unwrap();
        assert!(
            !reviewed_target_shape_is_canonical(&db, 19).unwrap(),
            "the actual version must match the historical receipt target"
        );
        assert!(
            !reviewed_target_shape_is_canonical(&db, 20).unwrap(),
            "changing only user_version cannot invent schema20 audit columns"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn schema19_legacy_text_profile_keeps_its_digest_but_checks_exact_retained_rows() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("beads.db");
        let fixture = include_bytes!(
            "../../../../tests/fixtures/schema_migration/schema19_v076_release.db.gz"
        );
        let mut released = Vec::new();
        flate2::read::GzDecoder::new(&fixture[..])
            .read_to_end(&mut released)
            .unwrap();
        fs::write(&db, released).unwrap();
        let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
        conn.execute("INSERT INTO config (key, value) VALUES ('raw_text', CAST(X'80' AS TEXT))")
            .unwrap();
        conn.execute("CREATE TABLE operator_raw_text (payload TEXT)")
            .unwrap();
        conn.execute("INSERT INTO operator_raw_text VALUES (CAST(X'80' AS TEXT))")
            .unwrap();
        close_connection(conn).unwrap();
        let plan = build_plan(&db).unwrap();
        let current = plan.forecast.as_ref().unwrap();
        assert_eq!(
            current.schema19_preservation.as_ref().unwrap().profile,
            SCHEMA19_PRESERVATION_PROFILE
        );
        verify_reviewed_profile(&db, current, true).unwrap();

        let mut historical = current.clone();
        historical.to_version = 19;
        historical.gate_reporter_columns_added = false;
        historical.comment_revisions_added = false;
        historical.schema19_runtime_upgrade =
            with_preservation_snapshot(&db, reviewed_runtime_schema_upgrade).unwrap();
        let legacy_proof = capture_reviewed_state_preservation_with_text_encoding(
            &db,
            &historical,
            PreservationTextEncoding::LegacyLossyUtf8,
        )
        .unwrap()
        .unwrap();
        historical.schema19_preservation = Some(Schema19PreservationProfile {
            profile: LEGACY_SCHEMA19_PRESERVATION_PROFILE.to_owned(),
            source_sha256: schema19_preservation_digest(
                &legacy_proof,
                LEGACY_SCHEMA19_PRESERVATION_PROFILE,
            )
            .unwrap(),
        });
        verify_reviewed_profile(&db, &historical, true).unwrap();
        let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
        conn.execute("UPDATE config SET value=CAST(X'81' AS TEXT) WHERE key='raw_text'")
            .unwrap();
        close_connection(conn).unwrap();
        assert_eq!(logical_witness(&db).unwrap(), plan.logical_witness);
        verify_reviewed_profile(&db, &historical, true)
            .expect("old receipt digests keep their historical meaning");
        assert!(verify_reviewed_profile(&db, current, true).is_err());
        assert_ne!(build_plan(&db).unwrap().plan_token, plan.plan_token);

        let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
        conn.execute("UPDATE config SET value=CAST(X'80' AS TEXT) WHERE key='raw_text'")
            .unwrap();
        close_connection(conn).unwrap();
        assert_eq!(build_plan(&db).unwrap().plan_token, plan.plan_token);
        let run_dir = temp.path().join("retained-v1-profile");
        let before_dir = run_dir.join("before");
        ensure_new_directory(&run_dir).unwrap();
        ensure_new_directory(&before_dir).unwrap();
        let original = raw_family_witness(&db).unwrap();
        copy_family_to_backup(&db, &before_dir, &original).unwrap();
        let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
        conn.execute("BEGIN IMMEDIATE").unwrap();
        apply_reviewed_runtime_schema_upgrade_in_transaction(
            &conn,
            historical.schema19_runtime_upgrade.unwrap(),
        )
        .unwrap();
        conn.execute("COMMIT").unwrap();
        close_connection(conn).unwrap();
        verify_retained_migration_preservation(&db, &run_dir, &original, &historical)
            .expect("an unchanged historical v1 upgrade remains verifiable");
        let installed = logical_witness(&db).unwrap();
        let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
        conn.execute("UPDATE operator_raw_text SET payload=CAST(X'81' AS TEXT)")
            .unwrap();
        close_connection(conn).unwrap();
        assert_eq!(logical_witness(&db).unwrap(), installed);
        let error = verify_retained_migration_preservation(&db, &run_dir, &original, &historical)
            .expect_err("old receipt compatibility must not admit newer raw TEXT work");
        assert!(
            error
                .to_string()
                .contains("table operator_raw_text changed")
        );
        verify_backup_family(&db, &before_dir, &original).unwrap();
    }

    #[test]
    fn legacy_v13_receipt_preservation_recognizes_historical_hash_changes() {
        let (_temp, db_path, mut forecast) = preservation_fixture();
        forecast.from_version = 13;
        let proof = capture_reviewed_state_preservation(&db_path, &forecast).unwrap();
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        crate::storage::schema::execute_batch(
            &conn,
            r"
            UPDATE issues SET content_hash='new-derived-hash';
            DELETE FROM dirty_issues;
            INSERT INTO dirty_issues VALUES ('bd-1', 'migration-time');
            DELETE FROM export_hashes;
            ALTER TABLE issues ADD COLUMN prerequisites TEXT NOT NULL DEFAULT '';
        ",
        )
        .unwrap();
        close_connection(conn).unwrap();
        verify_reviewed_state_preservation(&db_path, proof.as_ref(), true).unwrap();
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("UPDATE issues SET title='lost original title'")
            .unwrap();
        close_connection(conn).unwrap();
        let error = verify_reviewed_state_preservation(&db_path, proof.as_ref(), true).unwrap_err();
        assert!(
            error.to_string().contains("table issues changed"),
            "{error}"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn schema19_historical_profiles_refuse_quote_only_retained_schema_drift() {
        const QUOTED_VIEW: &str = "CREATE VIEW operator_view AS SELECT \"missing\" AS value";
        const BARE_VIEW: &str = "CREATE VIEW operator_view AS SELECT missing AS value";
        for (profile, encoding) in [
            (
                LEGACY_SCHEMA19_PRESERVATION_PROFILE,
                PreservationTextEncoding::LegacyLossyUtf8,
            ),
            (
                PREVIOUS_SCHEMA19_PRESERVATION_PROFILE,
                PreservationTextEncoding::ExactBytes,
            ),
        ] {
            let temp = TempDir::new().unwrap();
            let db = temp.path().join("beads.db");
            let fixture = include_bytes!(
                "../../../../tests/fixtures/schema_migration/schema19_v076_release.db.gz"
            );
            let mut released = Vec::new();
            flate2::read::GzDecoder::new(&fixture[..])
                .read_to_end(&mut released)
                .unwrap();
            fs::write(&db, released).unwrap();
            let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
            conn.execute(QUOTED_VIEW).unwrap();
            close_connection(conn).unwrap();
            let plan = build_plan(&db).unwrap();
            let current = plan.forecast.as_ref().unwrap();
            let mut historical = current.clone();
            historical.to_version = 19;
            historical.gate_reporter_columns_added = false;
            historical.comment_revisions_added = false;
            historical.schema19_runtime_upgrade =
                with_preservation_snapshot(&db, reviewed_runtime_schema_upgrade).unwrap();
            let proof =
                capture_reviewed_state_preservation_with_text_encoding(&db, &historical, encoding)
                    .unwrap()
                    .unwrap();
            historical.schema19_preservation = Some(Schema19PreservationProfile {
                profile: profile.to_owned(),
                source_sha256: schema19_preservation_digest(&proof, profile).unwrap(),
            });
            verify_reviewed_profile(&db, &historical, true).unwrap();

            let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
            conn.execute("DROP VIEW operator_view").unwrap();
            conn.execute(BARE_VIEW).unwrap();
            close_connection(conn).unwrap();
            assert_eq!(logical_witness(&db).unwrap(), plan.logical_witness);
            verify_reviewed_profile(&db, &historical, true)
                .expect("historical digest compatibility is not a live preservation proof");
            assert!(verify_reviewed_profile(&db, current, true).is_err());
            assert_ne!(build_plan(&db).unwrap().plan_token, plan.plan_token);
            let error = verify_reviewed_state_preservation(&db, Some(&proof), false)
                .expect_err("the live source proof must retain identifier quotation");
            assert!(error.to_string().contains("view operator_view changed"));

            let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
            conn.execute("DROP VIEW operator_view").unwrap();
            conn.execute(QUOTED_VIEW).unwrap();
            close_connection(conn).unwrap();
            assert_eq!(build_plan(&db).unwrap().plan_token, plan.plan_token);
            let run_dir = temp.path().join("retained-historical-profile");
            let before_dir = run_dir.join("before");
            ensure_new_directory(&run_dir).unwrap();
            ensure_new_directory(&before_dir).unwrap();
            let original = raw_family_witness(&db).unwrap();
            copy_family_to_backup(&db, &before_dir, &original).unwrap();
            let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
            conn.execute("BEGIN IMMEDIATE").unwrap();
            apply_reviewed_runtime_schema_upgrade_in_transaction(
                &conn,
                historical.schema19_runtime_upgrade.unwrap(),
            )
            .unwrap();
            conn.execute("COMMIT").unwrap();
            close_connection(conn).unwrap();
            verify_retained_migration_preservation(&db, &run_dir, &original, &historical)
                .expect("unchanged installed v1/v2 upgrades remain verifiable");

            let installed = logical_witness(&db).unwrap();
            let conn = Connection::open(db.to_string_lossy().into_owned()).unwrap();
            conn.execute("DROP VIEW operator_view").unwrap();
            conn.execute(BARE_VIEW).unwrap();
            close_connection(conn).unwrap();
            assert_eq!(logical_witness(&db).unwrap(), installed);
            let error =
                verify_retained_migration_preservation(&db, &run_dir, &original, &historical)
                    .expect_err("old receipts must not authorize discarding later operator DDL");
            assert!(error.to_string().contains("view operator_view changed"));
        }
    }

    #[test]
    fn reviewed_preservation_rejects_changed_operator_schema_and_opaque_rowids() {
        let (_temp, db_path, forecast) = preservation_fixture();
        let proof = capture_reviewed_state_preservation(&db_path, &forecast).unwrap();
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("DROP INDEX operator_key").unwrap();
        conn.execute("CREATE INDEX operator_key ON operator_notes(key)")
            .unwrap();
        close_connection(conn).unwrap();
        let error = verify_reviewed_state_preservation(&db_path, proof.as_ref(), true).unwrap_err();
        assert!(
            error.to_string().contains("index operator_key changed"),
            "{error}"
        );

        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("CREATE TABLE opaque_rowids (rowid, _rowid_, oid, payload)")
            .unwrap();
        close_connection(conn).unwrap();
        let error = capture_reviewed_state_preservation(&db_path, &forecast).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("opaque_rowids shadows every hidden rowid alias"),
            "{error}"
        );
    }

    #[test]
    fn reviewed_preservation_keeps_noncanonical_managed_index_definitions() {
        for (table, name, source, canonical) in [
            (
                "issues",
                "idx_issues_content_hash",
                "CREATE UNIQUE INDEX idx_issues_content_hash ON issues(content_hash)",
                "CREATE INDEX idx_issues_content_hash ON issues(content_hash)",
            ),
            (
                "issues",
                "idx_issues_content_hash",
                "CREATE INDEX idx_issues_content_hash ON issues(content_hash COLLATE NOCASE)",
                "CREATE INDEX idx_issues_content_hash ON issues(content_hash)",
            ),
            (
                "issues",
                "idx_issues_content_hash",
                "CREATE INDEX idx_issues_content_hash ON issues(content_hash) WHERE content_hash IS NOT NULL",
                "CREATE INDEX idx_issues_content_hash ON issues(content_hash)",
            ),
            (
                "issues",
                "idx_issues_content_hash",
                "CREATE INDEX idx_issues_content_hash ON issues(title)",
                "CREATE INDEX idx_issues_content_hash ON issues(content_hash)",
            ),
            (
                "close_metadata",
                "idx_close_metadata_recorded_at",
                "CREATE UNIQUE INDEX idx_close_metadata_recorded_at ON close_metadata(recorded_at)",
                "CREATE INDEX idx_close_metadata_recorded_at ON close_metadata(recorded_at)",
            ),
            (
                "capacity_occupancy",
                "idx_capacity_occupancy_actor",
                "CREATE INDEX idx_capacity_occupancy_actor ON capacity_occupancy(actor) WHERE actor != ''",
                "CREATE INDEX idx_capacity_occupancy_actor ON capacity_occupancy(actor) WHERE actor IS NOT NULL",
            ),
        ] {
            let (_temp, db_path, forecast) = preservation_fixture();
            let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
            conn.execute("CREATE TABLE close_metadata (recorded_at TEXT, closed_by TEXT)")
                .unwrap();
            conn.execute("CREATE TABLE capacity_occupancy (actor TEXT)")
                .unwrap();
            conn.execute(source).unwrap();
            assert!(!is_reviewed_migration_managed_index(&conn, table, name));
            close_connection(conn).unwrap();
            let proof = capture_reviewed_state_preservation(&db_path, &forecast).unwrap();
            let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
            conn.execute(&format!("DROP INDEX {}", quote_identifier(name)))
                .unwrap();
            conn.execute(canonical).unwrap();
            assert!(is_reviewed_migration_managed_index(&conn, table, name));
            close_connection(conn).unwrap();
            let error =
                verify_reviewed_state_preservation(&db_path, proof.as_ref(), true).unwrap_err();
            assert!(
                error.to_string().contains(&format!("index {name} changed")),
                "{source}: {error}"
            );
        }
    }

    #[test]
    fn reviewed_preservation_retires_only_exact_historical_dependency_indexes() {
        for (sql, may_retire) in [
            (
                "CREATE INDEX idx_dependencies_issue_type ON dependencies(issue_id, type)",
                true,
            ),
            (
                "CREATE UNIQUE INDEX idx_dependencies_issue_type ON dependencies(issue_id, type)",
                false,
            ),
            (
                "CREATE INDEX idx_dependencies_issue_type ON operator_notes(key)",
                false,
            ),
        ] {
            let (_temp, db_path, forecast) = preservation_fixture();
            let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
            conn.execute(sql).unwrap();
            close_connection(conn).unwrap();
            let proof = capture_reviewed_state_preservation(&db_path, &forecast).unwrap();
            let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
            conn.execute("DROP INDEX idx_dependencies_issue_type")
                .unwrap();
            close_connection(conn).unwrap();
            let result = verify_reviewed_state_preservation(&db_path, proof.as_ref(), true);
            if may_retire {
                result.unwrap();
            } else {
                let error = result.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("index idx_dependencies_issue_type changed"),
                    "{sql}: {error}"
                );
            }
        }
    }

    #[test]
    fn reviewed_preservation_keeps_sequence_reservations_and_refuses_source_drift() {
        let (_temp, db_path, forecast) = preservation_fixture();
        let proof = capture_reviewed_state_preservation(&db_path, &forecast).unwrap();
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        crate::storage::schema::execute_batch(
            &conn,
            r"
            CREATE TABLE gate_result_history (id INTEGER PRIMARY KEY AUTOINCREMENT);
            INSERT INTO sqlite_sequence (name, seq) VALUES ('gate_result_history', 0);
        ",
        )
        .unwrap();
        close_connection(conn).unwrap();
        verify_reviewed_state_preservation(&db_path, proof.as_ref(), true).unwrap();
        assert!(
            verify_reviewed_state_preservation(&db_path, proof.as_ref(), false).is_err(),
            "an expected candidate addition is still forbidden source drift"
        );
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        assert_eq!(
            conn.execute("UPDATE sqlite_sequence SET seq=11 WHERE name='gate_result_history'")
                .unwrap(),
            1,
            "the fixture must change an existing sequence reservation"
        );
        assert_eq!(
            query_count(
                &conn,
                "SELECT seq FROM sqlite_sequence WHERE name='gate_result_history'"
            )
            .unwrap(),
            11
        );
        close_connection(conn).unwrap();
        let error = verify_reviewed_state_preservation(&db_path, proof.as_ref(), true).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unexpected new sequence reservation"),
            "{error}"
        );
    }

    #[test]
    fn reviewed_preservation_reconstructs_old_receipt_proof_without_opening_backups() {
        let (temp, db_path, forecast) = preservation_fixture();
        let run_dir = temp.path().join("retained-run");
        let before_dir = run_dir.join("before");
        ensure_new_directory(&before_dir).unwrap();
        let raw_before = raw_family_witness(&db_path).unwrap();
        copy_family_to_backup(&db_path, &before_dir, &raw_before).unwrap();
        verify_retained_migration_preservation(&db_path, &run_dir, &raw_before, &forecast).unwrap();
        verify_backup_family(&db_path, &before_dir, &raw_before).unwrap();

        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("UPDATE config SET rowid=81 WHERE rowid=8")
            .unwrap();
        close_connection(conn).unwrap();
        let error =
            verify_retained_migration_preservation(&db_path, &run_dir, &raw_before, &forecast)
                .unwrap_err();
        assert!(
            error.to_string().contains("table config changed"),
            "{error}"
        );
        verify_backup_family(&db_path, &before_dir, &raw_before).unwrap();
        assert_eq!(
            fs::read_dir(&run_dir).unwrap().count(),
            1,
            "disposable proof copies must not become retained recovery generations"
        );
    }

    /// Recovery refuses a frame-bearing WAL before it opens or copies anything
    /// (GH #556). Tests of a later recovery stage start from a truncated WAL so
    /// that refusal does not answer first.
    fn truncate_fixture_wal(db_path: &Path) {
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        close_connection(conn).unwrap();
        let wal_size = fs::metadata(family_component_path(db_path, "-wal"))
            .unwrap()
            .len();
        assert!(wal_size <= 32, "fixture WAL must hold no frames");
    }

    #[test]
    fn vacuum_candidate_never_opens_or_rewrites_live_wal_family() {
        let (_temp, migration) = reviewed_source_migration_context("beads.db", 17);
        let mut writer =
            Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
        writer.execute("PRAGMA journal_mode = WAL").unwrap();
        writer.execute("PRAGMA wal_autocheckpoint = 0").unwrap();
        writer
            .execute("UPDATE issues SET title = 'private vacuum source sentinel'")
            .unwrap();
        writer.close_without_checkpoint_in_place().unwrap();
        drop(writer);

        let logical_before = logical_witness(&migration.db_path).unwrap();
        let raw_before = raw_family_witness(&migration.db_path).unwrap();
        let wal_path = family_component_path(&migration.db_path, "-wal");
        assert!(
            fs::metadata(&wal_path).unwrap().len() > 32,
            "fixture must retain committed WAL frames"
        );

        let run_dir = migration.beads_dir.join("private-vacuum-source-test");
        let before_dir = run_dir.join("before");
        ensure_new_directory(&run_dir).unwrap();
        ensure_new_directory(&before_dir).unwrap();
        copy_family_to_backup(&migration.db_path, &before_dir, &raw_before).unwrap();
        verify_backup_family(&migration.db_path, &before_dir, &raw_before).unwrap();

        let candidate = maintenance_candidate_path(&migration.db_path, &run_dir).unwrap();
        require_absent_family(&candidate).unwrap();
        vacuum_candidate_from_private_source(&migration.db_path, &candidate, &run_dir, &raw_before)
            .unwrap();

        assert_eq!(
            raw_family_witness(&migration.db_path).unwrap(),
            raw_before,
            "VACUUM candidate construction must not touch any live family byte"
        );
        assert_eq!(logical_witness(&migration.db_path).unwrap(), logical_before);

        let candidate_logical = logical_witness(&candidate).unwrap();
        assert_eq!(candidate_logical.user_version, logical_before.user_version);
        assert_eq!(
            candidate_logical.contents_sha256,
            logical_before.contents_sha256
        );
        assert_eq!(candidate_logical.tables, logical_before.tables);
        assert!(
            run_dir
                .join("maintenance-vacuum-source")
                .join("beads.db")
                .is_file(),
            "the disposable source is retained for interrupted-migration diagnosis"
        );
    }

    #[test]
    fn engine_recovery_restores_framed_wal_index_without_changing_payload() {
        // GH #507 over GH #556: committed, uncheckpointed WAL frames are
        // recovered on a private copy, and only an index verified to expose
        // exactly those frames is published. The live main file and WAL keep
        // every byte (#556 forbids rewriting them); no checkpoint runs.
        if !crate::franken_sync::wal_index::ENGINE_READS_ON_DISK_WAL_INDEX {
            return;
        }
        let (_temp, migration, expected) = framed_wal_beside_poisoned_index();
        let before = recovery_family_witness(&migration.db_path).unwrap();
        execute_recover(&DoctorMigrateSchemaRecoverArgs { json: true }, &migration).unwrap();
        require_recovery_payload_unchanged(
            &before,
            &recovery_family_witness(&migration.db_path).unwrap(),
        )
        .unwrap();
        assert_eq!(logical_witness(&migration.db_path).unwrap(), expected);
        let conn = open_read_only(&migration.db_path).unwrap();
        let titles = conn.query("SELECT DISTINCT title FROM issues").unwrap();
        assert_eq!(titles.len(), 1);
        assert_eq!(
            titles[0].get(0).and_then(SqliteValue::as_text),
            Some("committed WAL recovery row")
        );
        close_connection(conn).unwrap();
        crate::franken_sync::wal_index::verify_recovered_index(&migration.db_path).unwrap();
        let run = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        verify_backup_family(&migration.db_path, &run.join("recovery-before"), &before).unwrap();
        assert!(run.join("recovery-complete.json").is_file());
    }

    /// The private index is verified at publication: one that hides the last
    /// commit is never installed over the live family, even though the
    /// private main file and WAL match the live ones byte for byte.
    #[test]
    fn engine_recovery_never_publishes_an_index_that_hides_committed_frames() {
        if !crate::franken_sync::wal_index::ENGINE_READS_ON_DISK_WAL_INDEX {
            return;
        }
        let (_temp, migration, _expected) = framed_wal_beside_poisoned_index();
        let raw_before = recovery_family_witness(&migration.db_path).unwrap();
        let probe_dir = migration.beads_dir.join("hidden-commit-probe");
        ensure_new_directory(&probe_dir).unwrap();
        copy_family_to_backup(&migration.db_path, &probe_dir, &raw_before).unwrap();
        let probe_db = backup_component_path(&probe_dir, &migration.db_path, "").unwrap();
        recover_existing_family(&probe_db, None, None).unwrap();
        let probe_shm = family_component_path(&probe_db, "-shm");
        let mut index = fs::read(&probe_shm).unwrap();
        let frames = u32::from_ne_bytes(index[16..20].try_into().unwrap());
        assert!(frames > 0, "the fixture keeps committed WAL frames");
        index[16..20].copy_from_slice(&(frames - 1).to_ne_bytes());
        let sum = sqlite_wal_checksum(&index[..40], [0, 0], cfg!(target_endian = "big"));
        index[40..44].copy_from_slice(&sum[0].to_ne_bytes());
        index[44..48].copy_from_slice(&sum[1].to_ne_bytes());
        index.copy_within(..48, 48);
        fs::write(&probe_shm, &index).unwrap();
        let error = publish_recovered_index(
            &migration.db_path,
            &probe_db,
            &raw_before,
            &migration.write_authority,
            None,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("nothing was published"),
            "{error}"
        );
        assert_eq!(
            recovery_family_witness(&migration.db_path).unwrap(),
            raw_before
        );
    }

    #[test]
    fn engine_recovery_admits_legacy_empty_wal_before_migration() {
        let (_temp, migration, expected) = engine_recovery_fixture(true);
        let before = recovery_family_witness(&migration.db_path).unwrap();
        execute_recover(&DoctorMigrateSchemaRecoverArgs { json: true }, &migration).unwrap();
        let after = logical_witness(&migration.db_path).unwrap();
        assert_eq!(after, expected);
        require_recovery_payload_unchanged(
            &before,
            &recovery_family_witness(&migration.db_path).unwrap(),
        )
        .unwrap();
        let run = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        verify_backup_family(&migration.db_path, &run.join("recovery-before"), &before).unwrap();
        assert_eq!(
            before.components.len(),
            1 + config::db_sidecar_suffixes().count()
        );
        assert!(run.join("recovery-complete.json").is_file());
        let plan = build_plan(&migration.db_path).unwrap();
        assert!(plan.eligible);
        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan.plan_token.unwrap(),
                json: true,
            },
            &migration,
        )
        .unwrap();
        let migrated = logical_witness(&migration.db_path).unwrap();
        assert_eq!(
            migrated.user_version,
            u32::try_from(CURRENT_SCHEMA_VERSION).unwrap()
        );
        assert_eq!(migrated.integrity_check, "ok");
    }

    /// A v17 WAL family whose index is poisoned, with committed WAL frames
    /// (`checkpoint == false`) or truncated to its header (`true`), plus its
    /// logical contents before the index was poisoned.
    fn engine_recovery_fixture(
        checkpoint: bool,
    ) -> (TempDir, MigrationContext, LogicalDatabaseWitness) {
        let (temp, migration) = reviewed_source_migration_context("beads.db", 17);
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("PRAGMA journal_mode=WAL").unwrap();
        conn.execute("UPDATE issues SET title='committed WAL recovery row'")
            .unwrap();
        if checkpoint {
            conn.execute("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        }
        close_connection(conn).unwrap();
        let wal_size = fs::metadata(family_component_path(&migration.db_path, "-wal"))
            .unwrap()
            .len();
        if checkpoint {
            assert!(wal_size <= 32, "checkpointed fixture has no WAL frames");
        } else {
            assert!(wal_size > 32, "fixture must retain committed WAL frames");
        }
        let expected = logical_witness(&migration.db_path).unwrap();
        let shm = family_component_path(&migration.db_path, "-shm");
        fs::write(&shm, vec![0_u8; 32_768]).unwrap();
        assert!(open_read_only(&migration.db_path).is_err());
        (temp, migration, expected)
    }

    /// A reviewed family whose committed, uncheckpointed WAL frames sit beside
    /// #507's poisoned index: both header copies initialized, with a zero page
    /// size, no frames and no salts. br classifies it as needing recovery.
    /// Whether the engine would also refuse to read it is engine behaviour,
    /// so it is not asserted here.
    fn framed_wal_beside_poisoned_index() -> (TempDir, MigrationContext, LogicalDatabaseWitness) {
        let (temp, migration) = reviewed_source_migration_context("beads.db", 17);
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("PRAGMA journal_mode=WAL").unwrap();
        conn.execute("UPDATE issues SET title='committed WAL recovery row'")
            .unwrap();
        close_connection(conn).unwrap();
        let wal = family_component_path(&migration.db_path, "-wal");
        assert!(
            fs::metadata(&wal).unwrap().len() > 32,
            "fixture must retain committed WAL frames"
        );
        let expected = logical_witness(&migration.db_path).unwrap();
        let mut shm = vec![0_u8; 32_768];
        for copy in [0, 48] {
            shm[copy..copy + 4].copy_from_slice(&3_007_000_u32.to_ne_bytes());
            shm[copy + 12] = 1;
        }
        fs::write(family_component_path(&migration.db_path, "-shm"), &shm).unwrap();
        assert!(engine_wal_index_needs_recovery(&migration.db_path).unwrap());
        (temp, migration, expected)
    }

    #[test]
    fn engine_recovery_refuses_peer_before_creating_backup() {
        let (_temp, migration) = reviewed_v14_migration_context();
        truncate_fixture_wal(&migration.db_path);
        let peer = crate::sync::DatabaseOpenerLease::register(&migration.db_path).unwrap();
        assert!(peer.is_registered());
        let before = recovery_family_witness(&migration.db_path).unwrap();
        let error =
            execute_recover(&DoctorMigrateSchemaRecoverArgs::default(), &migration).unwrap_err();
        assert!(error.to_string().contains("sole opener"));
        assert_eq!(before, recovery_family_witness(&migration.db_path).unwrap());
        assert!(!migration_runs_root(&migration.beads_dir).exists());
    }

    #[cfg(unix)]
    #[test]
    fn engine_recovery_refuses_engine_sidecar_symlink() {
        let (_temp, migration) = reviewed_v14_migration_context();
        truncate_fixture_wal(&migration.db_path);
        let outside = migration.beads_dir.join("outside-marker");
        fs::write(&outside, b"untouched").unwrap();
        let marker = family_component_path(&migration.db_path, ".fsqlite-migration-state");
        if marker.exists() {
            fs::rename(&marker, migration.beads_dir.join("retained-marker")).unwrap();
        }
        std::os::unix::fs::symlink(&outside, &marker).unwrap();
        let error =
            execute_recover(&DoctorMigrateSchemaRecoverArgs::default(), &migration).unwrap_err();
        assert!(error.to_string().contains("symlink"));
        assert_eq!(fs::read(&outside).unwrap(), b"untouched");
        assert!(!migration_runs_root(&migration.beads_dir).exists());
    }

    #[test]
    fn engine_recovery_preserves_prestate_when_private_open_fails() {
        let (_temp, migration) = reviewed_v14_migration_context();
        truncate_fixture_wal(&migration.db_path);
        fs::write(&migration.db_path, b"not a database").unwrap();
        let before = recovery_family_witness(&migration.db_path).unwrap();
        let error =
            execute_recover(&DoctorMigrateSchemaRecoverArgs::default(), &migration).unwrap_err();
        assert!(error.to_string().contains("private-recovery"));
        assert_eq!(before, recovery_family_witness(&migration.db_path).unwrap());
        let run = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        verify_backup_family(&migration.db_path, &run.join("recovery-before"), &before).unwrap();
        assert!(run.join("recovery-failed.json").is_file());
    }

    fn legacy_v15_migration_context() -> (TempDir, MigrationContext) {
        let temp = TempDir::new().unwrap();
        let beads_dir = temp.path().join(".beads");
        fs::create_dir(&beads_dir).unwrap();
        let db_path = beads_dir.join("beads.db");
        let conn = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
        crate::storage::schema::execute_batch(
            &conn,
            &crate::storage::schema::SCHEMA_SQL
                .replace("        prerequisites TEXT NOT NULL DEFAULT '',\n", "")
                .replace("        revision TEXT,\n", "")
                .replace(
                    "        assignee_at_report TEXT,\n        override_reason TEXT,\n",
                    "",
                )
                .replace("        closed_by TEXT,\n", ""),
        )
        .unwrap();
        crate::storage::schema::execute_batch(
            &conn,
            crate::storage::schema::LEGACY_V15_TEST_CORE_SQL,
        )
        .unwrap();
        crate::storage::schema::execute_batch(
            &conn,
            r#"
            UPDATE issues SET status = 'closed', closed_at = '2026-01-30T04:07:21Z'
                WHERE id = 'bd-legacy';
            INSERT INTO close_metadata
                (rowid, issue_id, closed_by_agent_name, closed_by_harness, closed_by_model,
                 bypassed_policy, bypass_reason, policy_gates_fired, recorded_at)
                VALUES (91, 'bd-legacy', 'historical-agent', 'historical-harness', 'historical-model',
                        1, 'reviewed exception', '["reviewed_gate"]', '2026-01-30T04:07:21Z');
            CREATE TABLE "operator'opaque" (key TEXT PRIMARY KEY, payload BLOB);
            INSERT INTO "operator'opaque" (rowid, key, payload) VALUES (991, 'retain', X'00FF');
            CREATE TABLE operator_without_rowid (key TEXT PRIMARY KEY, payload TEXT) WITHOUT ROWID;
            INSERT INTO operator_without_rowid VALUES ('retain', 'full operator value');
            DROP INDEX idx_labels_issue;
            CREATE INDEX idx_labels_issue ON labels(issue_id);
            DROP INDEX idx_blocked_cache_blocked_at;
            CREATE INDEX idx_blocked_cache_blocked_at ON blocked_issues_cache(blocked_at);
            DROP INDEX idx_config_key;
            CREATE INDEX IF NOT EXISTS idx_config_key ON config("key");
            "#,
        )
        .unwrap();
        close_connection(conn).unwrap();
        let write_authority = Arc::new(
            crate::sync::blocking_database_family_write_lock_with_timeout(
                &beads_dir,
                &db_path,
                Some(1000),
            )
            .unwrap(),
        );
        (
            temp,
            MigrationContext {
                beads_dir,
                db_path,
                write_authority,
            },
        )
    }

    fn apply_legacy_v15_upgrade(migration: &MigrationContext) -> AppliedMigrationReceipt {
        let plan = build_plan(&migration.db_path).expect("plan the reviewed legacy profile");
        assert!(plan.eligible);
        let forecast = plan.forecast.as_ref().unwrap();
        assert_eq!(
            (forecast.from_version, forecast.to_version),
            (15, u32::try_from(CURRENT_SCHEMA_VERSION).unwrap())
        );
        assert!(forecast.gate_reporter_columns_added);
        assert!(!forecast.dependency_type_key_added);
        assert!(forecast.prerequisites_column_added);
        assert_eq!(forecast.content_hash_rows_rebuilt, 0);
        let projection = forecast.legacy_v15_conversion.as_ref().unwrap();
        assert_eq!(projection.profile, LEGACY_V15_PROFILE);
        assert!(projection.closed_by_column_added);
        assert_eq!(projection.retired_indexes.len(), 7);
        assert!(projection.tables.iter().any(|table| {
            table.table.name == "operator_without_rowid" && !table.rowid_included
        }));
        assert!(projection.tables.iter().any(|table| {
            table.table.name == "jsonl_row_receipts"
                && table.table.row_count == 0
                && table.rowid_included
        }));
        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan.plan_token.unwrap(),
                json: false,
            },
            migration,
        )
        .expect("install the fully projected legacy conversion");
        let runs: Vec<_> = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(runs.len(), 1);
        let applied: AppliedMigrationReceipt = read_json(&runs[0].join("applied.json")).unwrap();
        assert!(applied.attested, "{:?}", applied.attestation_errors);
        assert!(applied.effects.legacy_v15_tables_converted);
        assert!(!applied.effects.dependency_type_key_added);
        applied
    }

    fn raw_legacy_payloads(db_path: &Path) -> Vec<String> {
        let conn = open_read_only(db_path).unwrap();
        let rows = [
            "SELECT rowid, id, title, content_hash FROM issues ORDER BY rowid",
            "SELECT rowid, * FROM dependencies ORDER BY rowid",
            "SELECT rowid, id, issue_id, author, text, created_at FROM comments ORDER BY rowid",
            "SELECT rowid, * FROM events ORDER BY rowid",
            "SELECT rowid, issue_id, closed_by_agent_name, closed_by_harness, closed_by_model, \
             bypassed_policy, bypass_reason, policy_gates_fired, recorded_at \
             FROM close_metadata ORDER BY rowid",
            "SELECT rowid, issue_id, marked_at FROM dirty_issues ORDER BY rowid",
            "SELECT rowid, * FROM export_hashes ORDER BY rowid",
            "SELECT rowid, parent_id, last_child FROM child_counters ORDER BY rowid",
            "SELECT rowid, * FROM labels ORDER BY rowid",
            "SELECT rowid, * FROM operator_notes ORDER BY rowid",
            "SELECT rowid, * FROM \"operator'opaque\" ORDER BY rowid",
            "SELECT * FROM operator_without_rowid ORDER BY key",
        ]
        .into_iter()
        .map(|sql| format!("{:?}", conn.query(sql).unwrap()))
        .collect();
        close_connection(conn).unwrap();
        rows
    }

    #[test]
    fn legacy_close_attribution_projection_is_receipt_bound_and_backward_compatible() {
        let (_temp, migration) = legacy_v15_migration_context();
        let conn = open_read_only(&migration.db_path).unwrap();
        let historical = legacy_v15_projection(&conn, true, false, false, false).unwrap();
        close_connection(conn).unwrap();
        let historical_json = serde_json::to_value(&historical).unwrap();
        assert!(historical_json.get("closed_by_column_added").is_none());
        assert!(historical_json.get("gate_reporter_columns_added").is_none());
        let restored: LegacyV15Projection = serde_json::from_value(historical_json).unwrap();
        assert!(!restored.closed_by_column_added);
        assert!(!restored.gate_reporter_columns_added);
        assert_eq!(restored, historical);
        verify_legacy_v15_projection(&migration.db_path, Some(&restored), true).unwrap();

        let plan = build_plan(&migration.db_path).unwrap();
        let mut changed_forecast = plan.forecast.clone().unwrap();
        let projection = changed_forecast.legacy_v15_conversion.as_mut().unwrap();
        assert!(projection.closed_by_column_added);
        projection.closed_by_column_added = false;
        assert_ne!(
            compute_plan_token(
                &plan.database_path,
                &plan.logical_witness,
                &changed_forecast,
            )
            .unwrap(),
            plan.plan_token.unwrap(),
            "changing the reviewed actor-column addition must invalidate the plan identity"
        );
    }

    #[test]
    fn reviewed_legacy_v15_plan_apply_and_undo_preserve_projected_data_and_source_bytes() {
        let (_temp, migration) = legacy_v15_migration_context();
        let payloads = raw_legacy_payloads(&migration.db_path);
        let applied = apply_legacy_v15_upgrade(&migration);
        assert_eq!(raw_legacy_payloads(&migration.db_path), payloads);
        let conn = open_read_only(&migration.db_path).unwrap();
        let closure = conn
            .query_row("SELECT closed_by, closed_by_agent_name FROM close_metadata WHERE issue_id = 'bd-legacy'")
            .unwrap();
        assert_eq!(closure.get(0), Some(&SqliteValue::Null));
        assert_eq!(
            query_count(
                &conn,
                "SELECT COUNT(*) FROM comments WHERE revision IS NOT NULL"
            )
            .unwrap(),
            0,
            "migration must not invent revisions for legacy comments",
        );
        assert_eq!(
            closure.get(1).and_then(SqliteValue::as_text),
            Some("historical-agent")
        );
        assert_eq!(
            conn.query("SELECT name, seq FROM sqlite_sequence WHERE name IN ('comments', 'events') ORDER BY name")
                .unwrap()
                .into_iter()
                .map(|row| row.values().to_vec())
                .collect::<Vec<_>>(),
            vec![
                vec![SqliteValue::from("comments"), SqliteValue::from(197_i64)],
                vec![SqliteValue::from("events"), SqliteValue::from(79_i64)],
            ]
        );
        assert!(conn.query("PRAGMA foreign_key_check").unwrap().is_empty());
        assert_eq!(integrity_check_messages(&conn).unwrap(), vec!["ok"]);
        close_connection(conn).unwrap();
        execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id: applied.run_id,
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .unwrap();
        assert_eq!(
            raw_family_witness(&migration.db_path).unwrap(),
            applied.raw_before
        );
        assert_eq!(
            logical_witness(&migration.db_path).unwrap(),
            applied.logical_before
        );
        assert_eq!(raw_legacy_payloads(&migration.db_path), payloads);
    }

    #[test]
    fn legacy_close_attribution_projection_rejects_a_fabricated_historical_closer() {
        let (_temp, migration) = legacy_v15_migration_context();
        let applied = apply_legacy_v15_upgrade(&migration);
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute(
            "UPDATE close_metadata SET closed_by = 'invented-closer' WHERE issue_id = 'bd-legacy'",
        )
        .unwrap();
        close_connection(conn).unwrap();
        let bytes_before = fs::read(&migration.db_path).unwrap();
        verify_legacy_v15_projection(
            &migration.db_path,
            applied.forecast.legacy_v15_conversion.as_ref(),
            false,
        )
        .expect_err("the migrated historical actor must remain NULL");
        let error = execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id: applied.run_id,
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .expect_err("undo must preserve changed attribution as newer work");
        assert!(error.to_string().contains("live database has changed"));
        assert_eq!(fs::read(&migration.db_path).unwrap(), bytes_before);
    }

    #[test]
    fn legacy_upgrade_plan_and_undo_bind_hidden_rowids_even_when_values_are_equal() {
        for mutation in [
            "UPDATE dependencies SET rowid = 2001 WHERE rowid = 11",
            "UPDATE \"operator'opaque\" SET rowid = 2002 WHERE rowid = 991",
            "UPDATE close_metadata SET rowid = 2004 WHERE rowid = 91",
        ] {
            let (_temp, migration) = legacy_v15_migration_context();
            let applied = apply_legacy_v15_upgrade(&migration);
            let logical_before = logical_witness(&migration.db_path).unwrap();
            let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
            conn.execute(mutation).unwrap();
            close_connection(conn).unwrap();
            assert_eq!(logical_witness(&migration.db_path).unwrap(), logical_before);
            let bytes_before = fs::read(&migration.db_path).unwrap();
            let error = execute_undo(
                &DoctorMigrateSchemaUndoArgs {
                    run_id: applied.run_id.clone(),
                    dry_run: false,
                    json: false,
                },
                &migration,
            )
            .expect_err("hidden rowid changes are newer work, despite equal ordinary values");
            assert!(
                error.to_string().contains("live database has changed"),
                "{error}"
            );
            assert_eq!(fs::read(&migration.db_path).unwrap(), bytes_before);
            assert!(
                !migration_runs_root(&migration.beads_dir)
                    .join(applied.run_id)
                    .join("undo-prepared.json")
                    .exists()
            );
        }

        let (_temp, migration) = legacy_v15_migration_context();
        let plan_before = build_plan(&migration.db_path).unwrap();
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("UPDATE dependencies SET rowid = 2003 WHERE rowid = 11")
            .unwrap();
        close_connection(conn).unwrap();
        let plan_after = build_plan(&migration.db_path).unwrap();
        assert_eq!(plan_before.logical_witness, plan_after.logical_witness);
        assert_ne!(plan_before.plan_token, plan_after.plan_token);
    }

    #[test]
    fn legacy_upgrade_refuses_stale_operator_constraints_even_with_equal_rows() {
        for (before, changed) in [
            ("a * (b + c) > 0", "a * b + c > 0"),
            ("\"null\" IS NULL", "null IS NULL"),
            ("\"1\" > 0", "1 > 0"),
            ("\"ALLOWED\" = 'ALLOWED'", "\"allowed\" = 'ALLOWED'"),
        ] {
            let (_temp, migration) = legacy_v15_migration_context();
            let declaration = |predicate| {
                format!(
                    "CREATE TABLE operator_constraint (a, b, c, \"null\", \"1\", CHECK({predicate}))"
                )
            };
            let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
            conn.execute(&declaration(before)).unwrap();
            close_connection(conn).unwrap();
            let plan_before = match build_plan(&migration.db_path) {
                Ok(plan) => plan,
                // FrankenSQLite 0.4.6+ evaluates CHECK expressions in
                // `integrity_check` without SQLite's double-quoted-string
                // fallback, so an unresolvable "ALLOWED" is reported as a
                // missing column where stock SQLite says ok. Planning then
                // refuses, which already keeps a stale plan from authorizing
                // anything.
                Err(error)
                    if before.contains("\"ALLOWED\"")
                        && error.to_string().contains("no such column: ALLOWED") =>
                {
                    continue;
                }
                Err(error) => panic!("plan for {before}: {error}"),
            };
            let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
            conn.execute("DROP TABLE operator_constraint").unwrap();
            conn.execute(&declaration(changed)).unwrap();
            let stored_after_sql = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type='table' AND name='operator_constraint'",
                )
                .unwrap()
                .get(0)
                .and_then(SqliteValue::as_text)
                .unwrap_or_default()
                .to_string();
            close_connection(conn).unwrap();
            let plan_after = build_plan(&migration.db_path).unwrap();
            // FrankenSQLite 0.5.1 enables DQS fallback by rewriting unresolved
            // double-quoted identifiers ("ALLOWED" / "allowed") into single-quoted
            // string literals ('ALLOWED' / 'allowed') before storing sqlite_master.
            // Single-quoted literals preserve case in the v1 token fingerprint, so
            // schema_sha256 already distinguishes that case alongside plan_token;
            // all other cases keep an identical v1 logical_witness and rely on
            // preserved_schema_sha256 in plan_token.
            if before.contains("\"ALLOWED\"") && stored_after_sql.contains("'allowed'") {
                assert_eq!(
                    plan_before.logical_witness.user_version,
                    plan_after.logical_witness.user_version
                );
                assert_eq!(
                    plan_before.logical_witness.integrity_check,
                    plan_after.logical_witness.integrity_check
                );
                assert_eq!(
                    plan_before.logical_witness.contents_sha256,
                    plan_after.logical_witness.contents_sha256
                );
                assert_eq!(
                    plan_before.logical_witness.tables,
                    plan_after.logical_witness.tables
                );
                assert_ne!(
                    plan_before.logical_witness.schema_sha256,
                    plan_after.logical_witness.schema_sha256
                );
            } else {
                assert_eq!(plan_before.logical_witness, plan_after.logical_witness);
            }
            assert_ne!(plan_before.plan_token, plan_after.plan_token);
            let bytes_before = fs::read(&migration.db_path).unwrap();
            execute_apply(
                &DoctorMigrateSchemaApplyArgs {
                    plan_token: plan_before.plan_token.unwrap(),
                    json: false,
                },
                &migration,
            )
            .expect_err("an old plan cannot authorize different operator constraints");
            assert_eq!(fs::read(&migration.db_path).unwrap(), bytes_before);
            assert!(!migration_runs_root(&migration.beads_dir).exists());
        }
    }

    fn apply_prerequisite_upgrade(migration: &MigrationContext) -> AppliedMigrationReceipt {
        let plan = build_plan(&migration.db_path).expect("plan v17 upgrade");
        assert!(plan.eligible);
        assert_eq!(
            (plan.from_version, plan.to_version),
            (17, current_schema_version().unwrap())
        );
        let forecast = plan.forecast.as_ref().expect("migration forecast");
        assert!(forecast.prerequisites_column_added);
        assert!(forecast.dependency_type_key_added);
        assert_eq!(forecast.content_hash_rows_rebuilt, 0);
        assert!(!forecast.gate_result_history_created);
        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan.plan_token.expect("plan token"),
                json: false,
            },
            migration,
        )
        .expect("apply v17 upgrade");
        let runs = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .expect("read runs")
            .map(|entry| entry.expect("run entry").path())
            .collect::<Vec<_>>();
        assert_eq!(runs.len(), 1);
        let applied: AppliedMigrationReceipt =
            read_json(&runs[0].join("applied.json")).expect("applied receipt");
        assert!(applied.attested, "{:?}", applied.attestation_errors);
        assert!(applied.effects.prerequisites_column_added);
        assert!(applied.effects.dependency_type_key_added);
        assert_eq!(applied.effects.content_hash_rows_rebuilt, 0);
        applied
    }

    fn seed_v17_auxiliary_rows(conn: &Connection) {
        crate::storage::schema::execute_batch(
            conn,
            "INSERT INTO labels (issue_id, label) VALUES ('bd-schema-rehearsal', 'handoff');
             INSERT INTO comments (issue_id, author, text)
                 VALUES ('bd-schema-rehearsal', 'reviewer', 'Preserve this audit trail');
             INSERT INTO events (issue_id, event_type, actor, new_value, harness)
                 VALUES ('bd-schema-rehearsal', 'created', 'owner', 'open', 'codex');
             INSERT INTO gate_results (issue_id, gate, provider, passed)
                 VALUES ('bd-schema-rehearsal', 'reviewed', 'reviewer', 1);
             INSERT INTO gate_result_history
                 (issue_id, from_status, to_status, status_revision, gate, provider, passed)
                 VALUES ('bd-schema-rehearsal', 'open', 'in_progress', 0, 'reviewed', 'reviewer', 1);
             INSERT INTO capacity_exemptions
                 (issue_id, capacity_kind, capacity_name, provider, reason, granted_by)
                 VALUES ('bd-schema-rehearsal', 'status', 'open', 'lead', 'external review', 'owner');
             INSERT INTO capacity_exemption_history
                 (issue_id, capacity_kind, capacity_name, action, provider, reason, actor)
                 VALUES ('bd-schema-rehearsal', 'status', 'open', 'grant', 'lead', 'external review', 'owner');
             INSERT INTO capacity_occupancy (issue_id, actor, harness, session)
                 VALUES ('bd-schema-rehearsal', 'owner', 'codex', 'original-session');
             INSERT INTO config (key, value) VALUES ('issue_prefix', 'bd');
             INSERT INTO metadata (key, value) VALUES ('needs_flush', 'true');
             INSERT INTO child_counters (parent_id, last_child) VALUES ('bd-schema-rehearsal', 7);",
        )
        .expect("seed v17 auxiliary state and history");
    }

    /// Before v20/v21 these audit records contain no reporter or revision
    /// evidence. The upgrade preserves their complete existing values and
    /// appends only unknown (NULL) evidence; the whole-row hashes must change.
    fn projected_v17_audit_tables(conn: &Connection) -> Vec<LogicalTableWitness> {
        [("comments", 1), ("gate_result_history", 2)]
            .into_iter()
            .map(|(table, additions)| {
                let rows = conn
                    .query(&format!("SELECT * FROM {table}"))
                    .unwrap()
                    .into_iter()
                    .map(|row| {
                        let mut values = row.values().to_vec();
                        values.extend(std::iter::repeat_n(SqliteValue::Null, additions));
                        values
                    })
                    .collect::<Vec<_>>();
                assert!(
                    !rows.is_empty(),
                    "{table} must exercise existing audit records"
                );
                legacy_rows_projection(table, false, &rows).unwrap().table
            })
            .collect()
    }

    #[test]
    fn typed_key_plan_refuses_operator_foreign_keys_without_changing_source() {
        let (_temp, migration) = reviewed_source_migration_context("beads.db", 18);
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
        crate::storage::schema::execute_batch(
            &conn,
            r#"
            INSERT INTO issues (id, title) VALUES ('bd-target', 'Target');
            INSERT INTO dependencies (issue_id, depends_on_id)
                VALUES ('bd-schema-rehearsal', 'bd-target');
            CREATE TABLE "operator'notes" (
                source TEXT, target TEXT, note TEXT,
                FOREIGN KEY (source, target)
                    REFERENCES "DEPENDENCIES" (issue_id, depends_on_id) ON DELETE CASCADE
            );
            INSERT INTO "operator'notes" VALUES
                ('bd-schema-rehearsal', 'bd-target', 'preserve this relationship');
            "#,
        )
        .unwrap();
        close_connection(conn).unwrap();
        let raw_before = raw_family_witness(&migration.db_path).unwrap();
        let logical_before = logical_witness(&migration.db_path).unwrap();
        let error =
            build_plan(&migration.db_path).expect_err("pair foreign key cannot survive widening");
        assert!(error.to_string().contains("operator'notes"), "{error}");
        assert!(
            error
                .to_string()
                .contains("foreign key referencing dependencies"),
            "{error}"
        );
        assert_eq!(raw_family_witness(&migration.db_path).unwrap(), raw_before);
        assert_eq!(logical_witness(&migration.db_path).unwrap(), logical_before);
        assert!(!migration_runs_root(&migration.beads_dir).exists());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn reviewed_v18_typed_key_preserves_data_and_restores_source_bytes() {
        let (_temp, migration) = reviewed_source_migration_context("beads.db", 18);
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
        seed_v17_auxiliary_rows(&conn);
        crate::storage::schema::execute_batch(
            &conn,
            r#"
            UPDATE issues SET prerequisites = '- [x] original input',
                acceptance_criteria = '- [ ] final outcome', content_hash = 'original-hash';
            INSERT INTO issues (id, title) VALUES ('bd-target', 'Dependency target');
            INSERT INTO dependencies
                (rowid, issue_id, depends_on_id, type, created_at, created_by, metadata, thread_id)
                VALUES (41, 'bd-schema-rehearsal', 'bd-target', 'blocks',
                        '2026-01-30 04:07:21', 'original-actor', '{"keep":"payload"}', 'thread-19');
            DROP INDEX idx_dependencies_thread;
            "#,
        )
        .unwrap();
        let projected_audit_tables = projected_v17_audit_tables(&conn);
        close_connection(conn).unwrap();
        let plan =
            build_plan(&migration.db_path).expect("plan canonical v18 with a missing owned index");
        assert!(plan.eligible);
        assert_eq!(
            (plan.from_version, plan.to_version),
            (18, current_schema_version().unwrap())
        );
        let forecast = plan.forecast.unwrap();
        assert!(forecast.dependency_type_key_added);
        assert!(!forecast.prerequisites_column_added);
        assert_eq!(forecast.content_hash_rows_rebuilt, 0);
        assert!(!forecast.gate_result_history_created);
        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan.plan_token.unwrap(),
                json: false,
            },
            &migration,
        )
        .expect("apply typed-key migration and repair owned index");
        let runs = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(runs.len(), 1);
        let applied: AppliedMigrationReceipt = read_json(&runs[0].join("applied.json")).unwrap();
        assert!(applied.attested, "{:?}", applied.attestation_errors);
        assert!(applied.effects.dependency_type_key_added);
        assert!(!applied.effects.prerequisites_column_added);
        let mut expected_tables = applied.logical_before.tables.clone();
        for projected in projected_audit_tables {
            let existing = expected_tables
                .iter_mut()
                .find(|table| table.name == projected.name)
                .unwrap();
            assert_eq!(existing.row_count, projected.row_count);
            assert_ne!(existing.rows_sha256, projected.rows_sha256);
            *existing = projected;
        }
        expected_tables.push(
            legacy_rows_projection("jsonl_row_receipts", true, &[])
                .unwrap()
                .table,
        );
        expected_tables.sort_by(|left, right| left.name.cmp(&right.name));
        assert_eq!(
            applied.logical_after.as_ref().unwrap().tables,
            expected_tables
        );
        let conn = open_read_only(&migration.db_path).unwrap();
        let rows = conn
            .query("SELECT rowid, metadata, thread_id FROM dependencies")
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get(0).and_then(SqliteValue::as_integer), Some(41));
        assert_eq!(
            rows[0].get(1).and_then(SqliteValue::as_text),
            Some(r#"{"keep":"payload"}"#)
        );
        assert_eq!(
            rows[0].get(2).and_then(SqliteValue::as_text),
            Some("thread-19")
        );
        assert_eq!(
            conn.query("SELECT name FROM sqlite_schema WHERE name = 'idx_dependencies_thread'")
                .unwrap()
                .len(),
            1
        );
        close_connection(conn).unwrap();
        execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id: applied.run_id,
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .expect("undo v18 upgrade");
        assert_eq!(
            raw_family_witness(&migration.db_path).unwrap(),
            applied.raw_before
        );
        assert_eq!(
            logical_witness(&migration.db_path).unwrap(),
            applied.logical_before
        );
    }

    #[test]
    fn reviewed_v17_prerequisite_upgrade_preserves_rows_and_undo_bytes() {
        let (_temp, migration) = reviewed_source_migration_context("beads.db", 17);
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned())
            .expect("open v17 source");
        conn.execute(
            "UPDATE issues SET acceptance_criteria = '- [ ] final outcome',
             content_hash = 'preserved-source-hash' WHERE id = 'bd-schema-rehearsal'",
        )
        .expect("seed distinct acceptance criteria");
        conn.execute(
            "INSERT INTO dirty_issues (issue_id, marked_at)
             VALUES ('bd-schema-rehearsal', '2026-09-09T01:00:00Z')",
        )
        .expect("seed dirty bookkeeping");
        conn.execute(
            "INSERT INTO export_hashes (issue_id, content_hash, exported_at)
             VALUES ('bd-schema-rehearsal', 'previous-export', '2026-09-09T00:00:00Z')",
        )
        .expect("seed export bookkeeping");
        seed_v17_auxiliary_rows(&conn);
        let source_row = conn.query_row("SELECT * FROM issues").expect("source row");
        let projected_audit_tables = projected_v17_audit_tables(&conn);
        close_connection(conn).expect("close source");
        let applied = apply_prerequisite_upgrade(&migration);
        let after = applied
            .logical_after
            .as_ref()
            .expect("attested after state");
        for table in applied
            .logical_before
            .tables
            .iter()
            .filter(|t| t.name != "issues")
        {
            let expected = projected_audit_tables
                .iter()
                .find(|projected| projected.name == table.name)
                .unwrap_or(table);
            assert_eq!(
                after.tables.iter().find(|t| t.name == table.name),
                Some(expected)
            );
        }
        let conn = open_read_only(&migration.db_path).expect("open migrated database");
        let row = conn
            .query_row("SELECT * FROM issues")
            .expect("migrated row");
        for index in 0..38 {
            assert_eq!(row.get(index), source_row.get(index), "column {index}");
        }
        assert_eq!(row.get(38).and_then(SqliteValue::as_text), Some(""));
        close_connection(conn).expect("close migrated database");
        execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id: applied.run_id,
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .expect("undo v17 migration");
        assert_eq!(
            raw_family_witness(&migration.db_path).expect("restored bytes"),
            applied.raw_before
        );
        assert_eq!(
            logical_witness(&migration.db_path).expect("restored contents"),
            applied.logical_before
        );
    }

    #[test]
    fn reviewed_v17_prerequisite_write_stales_undo_and_preserves_acceptance() {
        let (_temp, migration) = reviewed_source_migration_context("beads.db", 17);
        let applied = apply_prerequisite_upgrade(&migration);
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned())
            .expect("open migrated database");
        conn.execute(
            "UPDATE issues SET acceptance_criteria = '- [ ] outcome',
             prerequisites = '- [x] input ready' WHERE id = 'bd-schema-rehearsal'",
        )
        .expect("write distinct prerequisite content");
        close_connection(conn).expect("close write");
        let before_refusal = logical_witness(&migration.db_path).expect("post-write witness");
        let error = execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id: applied.run_id,
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .expect_err("undo must preserve subsequent prerequisite writes");
        assert!(
            error.to_string().contains("live database has changed"),
            "{error}"
        );
        assert_eq!(
            logical_witness(&migration.db_path).expect("after refusal"),
            before_refusal
        );
        let conn = open_read_only(&migration.db_path).expect("read refused state");
        let row = conn
            .query_row("SELECT acceptance_criteria, prerequisites FROM issues")
            .expect("read independent fields");
        assert_eq!(
            row.get(0).and_then(SqliteValue::as_text),
            Some("- [ ] outcome")
        );
        assert_eq!(
            row.get(1).and_then(SqliteValue::as_text),
            Some("- [x] input ready")
        );
        close_connection(conn).expect("close read");
    }

    #[test]
    fn prerequisite_upgrade_plan_rejects_false_version_and_malformed_column() {
        for (statements, expected_error) in [
            (
                vec!["PRAGMA user_version = 19"],
                "unsupported historical shape for core table issues",
            ),
            (
                vec!["ALTER TABLE issues ADD COLUMN prerequisites TEXT NOT NULL DEFAULT ''"],
                "unsupported historical shape for core table issues",
            ),
            (
                vec![
                    "ALTER TABLE issues ADD COLUMN prerequisites TEXT DEFAULT ''",
                    "PRAGMA user_version = 19",
                ],
                "unsupported historical shape for core table issues",
            ),
        ] {
            let (_temp, migration) = reviewed_source_migration_context("beads.db", 17);
            let conn = Connection::open(migration.db_path.to_string_lossy().into_owned())
                .expect("open source");
            for statement in statements {
                conn.execute(statement)
                    .expect("install malformed declaration");
            }
            close_connection(conn).expect("close malformed source");
            let before = logical_witness(&migration.db_path).expect("before witness");
            let error = build_plan(&migration.db_path).expect_err("refuse malformed source");
            assert!(error.to_string().contains(expected_error), "{error}");
            assert_eq!(
                logical_witness(&migration.db_path).expect("after witness"),
                before
            );
            assert!(!migration_runs_root(&migration.beads_dir).exists());
        }
    }

    #[test]
    fn reviewed_migration_preserves_extension_unique_index_ddl_and_enforcement() {
        const EXTENSION_INDEX_NAME: &str = "extension_records_external_key_unique";
        const EXTENSION_INDEX_DDL: &str = "CREATE UNIQUE INDEX extension_records_external_key_unique ON extension_records(external_key)";

        let (_temp, migration) = reviewed_v14_migration_context();
        let source_conn =
            Connection::open(migration.db_path.to_string_lossy().into_owned()).expect("open db");
        source_conn
            .execute(
                "CREATE TABLE extension_records (
                    external_key TEXT NOT NULL,
                    payload TEXT NOT NULL
                )",
            )
            .expect("create extension table");
        source_conn
            .execute(EXTENSION_INDEX_DDL)
            .expect("create extension unique index");
        source_conn
            .execute(
                "INSERT INTO extension_records (external_key, payload)
                 VALUES ('stable-key', 'before-migration')",
            )
            .expect("seed extension row");
        let source_index_sql = source_conn
            .query_row(&format!(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = \
                 '{EXTENSION_INDEX_NAME}'"
            ))
            .expect("read source extension index DDL")
            .get(0)
            .and_then(SqliteValue::as_text)
            .expect("extension index DDL is text")
            .to_string();
        assert_eq!(source_index_sql, EXTENSION_INDEX_DDL);
        close_connection(source_conn).expect("close extension fixture");

        let plan = build_plan(&migration.db_path).expect("build reviewed migration plan");
        assert_eq!(
            plan.from_version, 14,
            "fixture must exercise a real migration"
        );
        assert!(plan.to_version > plan.from_version);
        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan.plan_token.expect("plan token"),
                json: false,
            },
            &migration,
        )
        .expect("apply reviewed migration with extension index");

        let migrated_conn =
            Connection::open(migration.db_path.to_string_lossy().into_owned()).expect("open db");
        let migrated_index_sql = migrated_conn
            .query_row(&format!(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = \
                 '{EXTENSION_INDEX_NAME}'"
            ))
            .expect("extension index survives migration")
            .get(0)
            .and_then(SqliteValue::as_text)
            .expect("migrated extension index DDL is text")
            .to_string();
        assert_eq!(
            migrated_index_sql, source_index_sql,
            "reviewed migration must preserve non-br index DDL exactly"
        );

        let duplicate_error = migrated_conn
            .execute(
                "INSERT INTO extension_records (external_key, payload)
                 VALUES ('stable-key', 'duplicate')",
            )
            .expect_err("extension unique index must remain enforced");
        let duplicate_message = duplicate_error.to_string().to_ascii_lowercase();
        assert!(
            duplicate_message.contains("unique") || duplicate_message.contains("constraint"),
            "expected unique/constraint failure, got: {duplicate_error}"
        );
        let row_count = migrated_conn
            .query_row("SELECT COUNT(*) FROM extension_records")
            .expect("count extension rows")
            .get(0)
            .and_then(SqliteValue::as_integer)
            .expect("extension row count is integer");
        assert_eq!(row_count, 1, "failed duplicate insert must not add a row");
        close_connection(migrated_conn).expect("close migrated extension fixture");
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "the end-to-end apply-and-undo proof is clearest as one ordered scenario"
    )]
    fn reviewed_plan_apply_and_undo_round_trip_exact_logical_state() {
        let (_temp, migration) = reviewed_v14_migration_context();
        // A missing known index is repairable derived state. Plan must still
        // permit it, apply must recreate it, and undo must restore its absence.
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned())
            .expect("open source to remove a known index");
        conn.execute("DROP INDEX idx_issues_ready")
            .expect("remove known index");
        close_connection(conn).expect("close source with missing index");
        let plan = build_plan(&migration.db_path).expect("build plan");
        assert!(plan.eligible);
        assert_eq!(plan.from_version, 14);
        assert_eq!(
            plan.to_version,
            crate::storage::schema::CURRENT_SCHEMA_VERSION as u32
        );
        let original_logical = plan.logical_witness.clone();
        let token = plan.plan_token.expect("plan token");

        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: token,
                json: false,
            },
            &migration,
        )
        .expect("apply reviewed migration");

        let runs_root = migration_runs_root(&migration.beads_dir);
        let run_ids: Vec<String> = fs::read_dir(&runs_root)
            .expect("read runs")
            .map(|entry| {
                entry
                    .expect("run entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(run_ids.len(), 1, "one migration run should be recorded");
        let run_id = &run_ids[0];
        let applied: AppliedMigrationReceipt =
            read_json(&runs_root.join(run_id).join("applied.json")).expect("applied receipt");
        assert_eq!(
            applied
                .logical_after
                .as_ref()
                .expect("attested logical state")
                .user_version,
            crate::storage::schema::CURRENT_SCHEMA_VERSION as u32
        );
        assert!(applied.attested);
        assert!(applied.forecast.post_migration_maintenance);
        assert!(applied.effects.post_migration_maintenance_completed);
        let marker: CommitReadyMigrationReceipt =
            read_json(&runs_root.join(run_id).join("commit-ready.json"))
                .expect("commit-ready receipt");
        let mut malformed_applied = applied.clone();
        malformed_applied
            .raw_after
            .as_mut()
            .expect("raw committed witness")
            .components
            .pop();
        let malformed_error = validate_applied_against_commit_ready(
            &malformed_applied,
            &marker,
            &runs_root.join(run_id),
        )
        .expect_err("malformed raw committed witness must be rejected");
        assert!(
            malformed_error.to_string().contains("raw witness"),
            "causal raw-witness validation error must remain visible: {malformed_error}"
        );
        assert_eq!(
            applied
                .logical_after
                .as_ref()
                .expect("attested logical state")
                .integrity_check,
            "ok"
        );
        assert!(runs_root.join(run_id).join("before/beads.db").is_file());

        execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id: run_id.clone(),
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .expect("undo reviewed migration");
        assert_eq!(
            logical_witness(&migration.db_path).expect("restored witness"),
            original_logical
        );
        assert!(runs_root.join(run_id).join("undone.json").is_file());
        let quarantine = runs_root.join(run_id).join("undo-quarantine");
        assert!(
            fs::read_dir(quarantine)
                .expect("read quarantine")
                .next()
                .is_some(),
            "undo must retain the displaced applied state"
        );
        let completed: UndoReceipt =
            read_json(&runs_root.join(run_id).join("undone.json")).expect("completed undo receipt");
        let mut inconsistent = completed.clone();
        inconsistent.logical_expected_before.user_version += 1;
        let inconsistent_error = validate_completed_undo_receipt(
            &inconsistent,
            &DoctorMigrateSchemaUndoArgs {
                run_id: run_id.clone(),
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .expect_err("completed undo receipt must remain bound to the applied receipt");
        assert!(
            inconsistent_error
                .to_string()
                .contains("internally inconsistent"),
            "causal completed-receipt error must remain visible: {inconsistent_error}"
        );
        execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id: run_id.clone(),
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .expect("completed undo must be idempotent");
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn undo_atomically_displaces_the_authority_held_main_with_hardlink_aliases() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let plan = build_plan(&migration.db_path).expect("build plan");
        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan.plan_token.expect("plan token"),
                json: false,
            },
            &migration,
        )
        .expect("apply reviewed migration");
        let run_dir = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .expect("read migration runs")
            .next()
            .expect("one run")
            .expect("run entry")
            .path();
        let run_id = run_dir
            .file_name()
            .and_then(|value| value.to_str())
            .expect("UTF-8 run id")
            .to_string();
        let applied_alias = migration.beads_dir.join("applied-generation-alias.db");
        fs::hard_link(&migration.db_path, &applied_alias).expect("create applied hardlink alias");
        let applied_identity = fs::metadata(&applied_alias).expect("alias metadata");

        execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id,
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .expect("undo through atomic prelocked exchange");

        let quarantine_root = run_dir.join("undo-quarantine");
        let quarantine_dir = fs::read_dir(&quarantine_root)
            .expect("read quarantine root")
            .next()
            .expect("one quarantine")
            .expect("quarantine entry")
            .path();
        let quarantined_main = backup_component_path(&quarantine_dir, &migration.db_path, "")
            .expect("quarantine main");
        let quarantined_identity = fs::metadata(&quarantined_main).expect("quarantined metadata");
        let restored_identity = fs::metadata(&migration.db_path).expect("restored metadata");
        assert!(
            same_file_identity(&applied_identity, &quarantined_identity),
            "the alias-visible applied inode must be retained, not copied or overwritten"
        );
        assert!(
            !same_file_identity(&applied_identity, &restored_identity),
            "the canonical path must atomically adopt the prelocked original inode"
        );
        migration
            .write_authority
            .verify_database_authority()
            .expect("restored canonical inode remains authoritative");
    }

    #[test]
    fn reviewed_apply_refuses_stale_plan_before_creating_a_run() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let plan = build_plan(&migration.db_path).expect("build plan");
        let token = plan.plan_token.expect("plan token");

        let conn =
            Connection::open(migration.db_path.to_string_lossy().into_owned()).expect("open db");
        conn.execute(
            "UPDATE issues SET title = 'Changed after plan' WHERE id = 'bd-schema-rehearsal'",
        )
        .expect("change planned state");
        close_connection(conn).expect("close changed db");

        let error = execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: token,
                json: false,
            },
            &migration,
        )
        .expect_err("stale token must be refused");
        assert!(error.to_string().contains("plan token is stale"), "{error}");
        assert!(
            !migration_runs_root(&migration.beads_dir).exists(),
            "a stale token must be refused before allocating recovery artifacts"
        );
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "each released source shape exercises the complete private-candidate installer"
    )]
    fn reviewed_upgrades_preserve_sparse_rowids_and_database_only_state() {
        for version in 13..=18 {
            let fixture_version = match version {
                13 | 14 => 14,
                15..=17 => 17,
                _ => 18,
            };
            let (_temp, migration) = reviewed_source_migration_context("beads.db", fixture_version);
            let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
            if version < 16 {
                conn.execute("DROP TABLE capacity_exemption_history")
                    .unwrap();
                conn.execute("DROP TABLE capacity_exemptions").unwrap();
            }
            if version < 17 {
                conn.execute("DROP TABLE capacity_occupancy").unwrap();
            }
            conn.execute(&format!("PRAGMA user_version={version}"))
                .unwrap();
            crate::storage::schema::execute_batch(&conn, r"
                UPDATE issues SET rowid=22000;
                INSERT INTO issues (rowid, id, title) VALUES (900000, 'bd-target', 'second sparse issue');
                INSERT INTO dependencies (rowid, issue_id, depends_on_id, type, created_by, metadata, thread_id)
                    VALUES (1001, 'bd-schema-rehearsal', 'bd-target', 'blocks', 'original-author', X'00FF', 'private-thread');
                INSERT INTO labels (rowid, issue_id, label)
                    VALUES (1101, 'bd-schema-rehearsal', 'database-only');
                INSERT INTO comments (id, issue_id, author, text)
                    VALUES (1203, 'bd-schema-rehearsal', 'original-author', 'full audit comment');
                INSERT INTO events (id, issue_id, event_type, actor, old_value, new_value, agent_name, harness, model)
                    VALUES (20005, 'bd-schema-rehearsal', 'updated', 'original-actor', 'old', 'new', 'original-agent', 'original-harness', 'original-model');
                UPDATE sqlite_sequence SET seq=40000 WHERE name='events';
                INSERT INTO config (rowid, key, value) VALUES
                    (55, 'editor', 'old-value'), (55555, 'editor', 'current-value');
                INSERT INTO metadata (rowid, key, value) VALUES
                    (77, 'operator.cursor', 'old-cursor'), (77777, 'operator.cursor', 'current-cursor');
                CREATE TABLE operator_notes (key TEXT, payload BLOB);
                INSERT INTO operator_notes (rowid, key, payload) VALUES
                    (4, 'first', X'00FF'), (444444, 'second', X'ABCD');
                CREATE TABLE operator_without_rowid (key TEXT PRIMARY KEY, payload BLOB) WITHOUT ROWID;
                INSERT INTO operator_without_rowid VALUES ('retain', X'0011FF');
            ").unwrap();
            let queries = [
                "SELECT rowid, id, title FROM issues ORDER BY rowid",
                "SELECT rowid, * FROM dependencies ORDER BY rowid",
                "SELECT rowid, * FROM labels ORDER BY rowid",
                "SELECT rowid, id, issue_id, author, text, created_at FROM comments ORDER BY rowid",
                "SELECT rowid, * FROM events ORDER BY rowid",
                "SELECT rowid, * FROM config ORDER BY rowid",
                "SELECT rowid, * FROM metadata ORDER BY rowid",
                "SELECT rowid, * FROM operator_notes ORDER BY rowid",
                "SELECT * FROM operator_without_rowid ORDER BY key",
                "SELECT name, seq FROM sqlite_sequence WHERE name IN ('comments', 'events') ORDER BY name",
            ];
            let original: Vec<_> = queries
                .iter()
                .map(|query| {
                    conn.query(query)
                        .unwrap()
                        .into_iter()
                        .map(|row| row.values().to_vec())
                        .collect::<Vec<_>>()
                })
                .collect();
            close_connection(conn).unwrap();
            let plan = build_plan(&migration.db_path).unwrap();
            let started = std::time::Instant::now();
            execute_apply(
                &DoctorMigrateSchemaApplyArgs {
                    plan_token: plan.plan_token.unwrap(),
                    json: false,
                },
                &migration,
            )
            .unwrap_or_else(|error| panic!("schema {version} upgrade failed: {error}"));
            eprintln!(
                "schema {version} sparse-rowid reviewed upgrade: {:?}",
                started.elapsed()
            );
            let conn = open_read_only(&migration.db_path).unwrap();
            for (query, expected) in queries.iter().zip(original) {
                let observed = conn
                    .query(query)
                    .unwrap()
                    .into_iter()
                    .map(|row| row.values().to_vec())
                    .collect::<Vec<_>>();
                assert_eq!(observed, expected, "schema {version}: {query}");
            }
            assert_eq!(
                query_user_version(&conn).unwrap(),
                u32::try_from(CURRENT_SCHEMA_VERSION).unwrap()
            );
            close_connection(conn).unwrap();
        }
    }

    #[test]
    fn reviewed_rowid_only_change_refuses_undo_and_interrupted_resume() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("INSERT INTO config (rowid, key, value) VALUES (76, 'editor', 'preserve-me')")
            .unwrap();
        close_connection(conn).unwrap();
        let plan = build_plan(&migration.db_path).unwrap();
        let plan_token = plan.plan_token.unwrap();
        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan_token.clone(),
                json: false,
            },
            &migration,
        )
        .unwrap();
        let run_dir = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let applied: AppliedMigrationReceipt = read_json(&run_dir.join("applied.json")).unwrap();
        let logical_before = logical_witness(&migration.db_path).unwrap();
        let conn = Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
        conn.execute("UPDATE config SET rowid=760 WHERE rowid=76")
            .unwrap();
        close_connection(conn).unwrap();
        assert_eq!(
            logical_witness(&migration.db_path).unwrap(),
            logical_before,
            "the old receipt's value multiset cannot detect this edit"
        );
        let raw_edited = raw_family_witness(&migration.db_path).unwrap();

        let error = execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id: applied.run_id.clone(),
                dry_run: true,
                json: false,
            },
            &migration,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("live database has changed"),
            "{error}"
        );
        assert!(stable_raw_eq(
            &raw_family_witness(&migration.db_path).unwrap(),
            &raw_edited
        ));
        assert!(!run_dir.join("undo-prepared.json").exists());

        // Model an old process that installed the candidate but stopped
        // before publishing applied.json. The persisted v1 logical witness
        // still agrees; resumption must reconstruct the stronger proof.
        fs::rename(
            run_dir.join("applied.json"),
            run_dir.join("applied-retained.json"),
        )
        .unwrap();
        let error = execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token,
                json: false,
            },
            &migration,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("table config changed"),
            "{error}"
        );
        assert!(!run_dir.join("applied.json").exists());
        assert!(stable_raw_eq(
            &raw_family_witness(&migration.db_path).unwrap(),
            &raw_edited
        ));
        verify_backup_family(
            &migration.db_path,
            &run_dir.join("before"),
            &applied.raw_before,
        )
        .unwrap();
    }

    #[test]
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        windows
    ))]
    fn failed_post_adoption_verification_restores_database_and_authority() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let raw_before = raw_family_witness(&migration.db_path).expect("original raw witness");
        let candidate_path = migration.beads_dir.join("candidate.db");
        let locked_stale_path = migration.beads_dir.join("locked-stale-candidate.db");
        let displaced_main = migration.beads_dir.join("displaced-original.db");
        fs::write(&candidate_path, b"candidate generation").expect("write candidate");
        fs::write(&locked_stale_path, b"stale locked generation")
            .expect("write stale locked generation");

        // Model a candidate-path replacement after the candidate inode was
        // locked but before installation. Adoption records the stale locked
        // inode, then its post-adoption verification rejects the different
        // inode that was actually installed.
        let replacement_lock = migration
            .write_authority
            .lock_database_replacement_candidate(&locked_stale_path)
            .expect("lock stale candidate inode");
        let error = install_compacted_candidate(
            &candidate_path,
            &migration.db_path,
            &displaced_main,
            replacement_lock,
            &migration.write_authority,
        )
        .expect_err("post-adoption identity mismatch must fail");

        assert!(
            error.to_string().contains("authority"),
            "failure should identify replacement authority: {error}"
        );
        assert_eq!(
            raw_family_witness(&migration.db_path).expect("restored raw witness"),
            raw_before,
            "the original database family must be restored exactly"
        );
        assert_eq!(
            fs::read(&candidate_path).expect("restored candidate"),
            b"candidate generation",
            "the rejected candidate must return to its staging path"
        );
        assert!(
            !displaced_main.exists(),
            "failure before original retention must not fabricate a displaced database"
        );
        migration
            .write_authority
            .verify_database_authority()
            .expect("restored original inode authority");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    fn pre_adoption_fence_rejects_same_byte_foreign_canonical_inode() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let original_metadata = fs::metadata(&migration.db_path).expect("original metadata");
        let foreign = migration.beads_dir.join("same-byte-foreign.db");
        let retained_original = migration.beads_dir.join("externally-retained-original.db");
        let candidate = migration.beads_dir.join("fenced-candidate.db");
        let displaced = migration.beads_dir.join("must-remain-absent.db");
        fs::copy(&migration.db_path, &foreign).expect("copy same-byte foreign inode");
        fs::write(&candidate, b"candidate generation").expect("write candidate");
        let replacement_lock = migration
            .write_authority
            .lock_database_replacement_candidate(&candidate)
            .expect("lock candidate");

        rename_path_no_replace(&migration.db_path, &retained_original)
            .expect("stage original outside canonical path");
        rename_path_no_replace(&foreign, &migration.db_path)
            .expect("install same-byte foreign canonical inode");
        let foreign_metadata = fs::metadata(&migration.db_path).expect("foreign metadata");
        assert!(
            !same_file_identity(&original_metadata, &foreign_metadata),
            "fixture must use a distinct inode with identical bytes"
        );

        let failure = install_compacted_candidate(
            &candidate,
            &migration.db_path,
            &displaced,
            replacement_lock,
            &migration.write_authority,
        )
        .expect_err("staged-original inode fence must reject a same-byte foreign target");
        assert_eq!(
            failure.disposition,
            CompactedInstallFailureDisposition::LiveStateUncertain
        );
        assert!(
            failure.to_string().contains("generation changed")
                || failure.to_string().contains("authority"),
            "causal inode mismatch must remain visible: {failure}"
        );
        assert_eq!(
            fs::read(&candidate).expect("candidate restored by compensating exchange"),
            b"candidate generation"
        );
        assert!(
            !displaced.exists(),
            "a rejected foreign target must never be accepted as the displaced original"
        );
        assert!(
            retained_original.is_file(),
            "the true original stays retained"
        );
    }

    #[test]
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        windows
    ))]
    fn post_install_directory_sync_failure_restores_original_main_and_authority() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let raw_before = raw_family_witness(&migration.db_path).expect("original raw witness");
        let candidate_path = migration.beads_dir.join("sync-failure-candidate.db");
        let displaced_dir = migration.beads_dir.join("sync-failure-displaced");
        fs::create_dir(&displaced_dir).expect("create displaced directory");
        let displaced_main = displaced_dir.join("beads.db");
        fs::write(&candidate_path, b"candidate generation").expect("write candidate");
        let replacement_lock = migration
            .write_authority
            .lock_database_replacement_candidate(&candidate_path)
            .expect("lock candidate inode");
        let sync_calls = std::cell::Cell::new(0_u32);

        let failure = install_compacted_candidate_with_sync(
            &candidate_path,
            &migration.db_path,
            &displaced_main,
            replacement_lock,
            &migration.write_authority,
            |_| {
                let call = sync_calls.get();
                sync_calls.set(call + 1);
                if call == 0 {
                    Err(BeadsError::Io(std::io::Error::other(
                        "forced post-install directory sync failure",
                    )))
                } else {
                    Ok(())
                }
            },
        )
        .expect_err("post-install sync failure must fail the installation");

        assert_eq!(
            failure.disposition,
            CompactedInstallFailureDisposition::OriginalRestored,
            "a successful compensating exchange and sync must prove restoration"
        );
        assert!(
            failure
                .to_string()
                .contains("forced post-install directory sync failure"),
            "the causal durability failure must remain visible: {failure}"
        );
        assert_eq!(
            raw_family_witness(&migration.db_path).expect("restored raw witness"),
            raw_before,
            "the original main and sidecars must remain byte-exact"
        );
        migration
            .write_authority
            .verify_database_authority()
            .expect("restored original inode authority");
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        assert_eq!(
            fs::read(&displaced_main).expect("retained rejected candidate"),
            b"candidate generation",
            "the rejected replacement must be retained without overwriting another path"
        );
        #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
        assert_eq!(
            fs::read(&candidate_path).expect("restored rejected candidate"),
            b"candidate generation",
            "the rejected replacement must return to its no-replace staging path"
        );
    }

    #[test]
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        windows
    ))]
    fn repeated_directory_sync_failure_is_reported_as_uncertain() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let candidate_path = migration.beads_dir.join("uncertain-sync-candidate.db");
        let displaced_dir = migration.beads_dir.join("uncertain-sync-displaced");
        fs::create_dir(&displaced_dir).expect("create displaced directory");
        let displaced_main = displaced_dir.join("beads.db");
        fs::write(&candidate_path, b"candidate generation").expect("write candidate");
        let replacement_lock = migration
            .write_authority
            .lock_database_replacement_candidate(&candidate_path)
            .expect("lock candidate inode");

        let failure = install_compacted_candidate_with_sync(
            &candidate_path,
            &migration.db_path,
            &displaced_main,
            replacement_lock,
            &migration.write_authority,
            |_| {
                Err(BeadsError::Io(std::io::Error::other(
                    "forced persistent directory sync failure",
                )))
            },
        )
        .expect_err("an unproved rollback must fail closed");

        assert_eq!(
            failure.disposition,
            CompactedInstallFailureDisposition::LiveStateUncertain,
            "the caller must not restore original sidecars without a durable rollback proof"
        );
        assert!(
            failure.to_string().contains("could not prove"),
            "uncertain disposition must explain the missing proof: {failure}"
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[allow(
        clippy::too_many_lines,
        reason = "the crash-resume fixture keeps each persisted state transition visible in order"
    )]
    fn commit_ready_marker_resumes_applied_receipt_and_normal_undo() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let original_logical = logical_witness(&migration.db_path).expect("original witness");
        let plan = build_plan(&migration.db_path).expect("build migration plan");
        let forecast = plan.forecast.clone().expect("eligible forecast");
        let plan_token = plan.plan_token.clone().expect("plan token");
        let run_id = allocate_run_id(&migration.beads_dir).expect("allocate run");
        let run_dir = migration_runs_root(&migration.beads_dir).join(&run_id);
        let before_dir = run_dir.join("before");
        ensure_new_directory(&before_dir).expect("create before directory");
        copy_family_to_backup(&migration.db_path, &before_dir, &plan.raw_witness)
            .expect("copy recovery family");
        verify_backup_family(&migration.db_path, &before_dir, &plan.raw_witness)
            .expect("verify recovery family");
        let marked_at = Utc::now().to_rfc3339();
        let prepared = PreparedMigrationReceipt {
            schema_version: PREPARED_SCHEMA.to_string(),
            run_id: run_id.clone(),
            database_path: plan.database_path.clone(),
            plan_token: plan_token.clone(),
            marked_at: marked_at.clone(),
            forecast: forecast.clone(),
            raw_before: plan.raw_witness,
            logical_before: plan.logical_witness,
        };
        write_json_new(&run_dir.join("prepared.json"), &prepared).expect("write prepared receipt");

        // Build the reviewed generation and stop at the actual crash point:
        // the namespace exchange has completed, but none of the post-install
        // directory barriers or authority finalization has run.
        let candidate_path =
            maintenance_candidate_path(&migration.db_path, &run_dir).expect("candidate path");
        let source_conn = Connection::open(migration.db_path.to_string_lossy().into_owned())
            .expect("open source");
        let escaped_candidate = candidate_path.to_string_lossy().replace('\'', "''");
        source_conn
            .execute(&format!("VACUUM INTO '{escaped_candidate}'"))
            .expect("build candidate");
        close_connection(source_conn).expect("close source");
        let candidate_conn = Connection::open(candidate_path.to_string_lossy().into_owned())
            .expect("open candidate");
        candidate_conn
            .execute("BEGIN IMMEDIATE")
            .expect("begin migration");
        let reviewed_effects = run_reviewed_schema_migration_steps_in_transaction(
            &candidate_conn,
            forecast.from_version,
            forecast.to_version,
            &marked_at,
        )
        .expect("run reviewed migration");
        candidate_conn.execute("COMMIT").expect("commit candidate");
        candidate_conn
            .execute("REINDEX")
            .expect("reindex candidate");
        candidate_conn
            .execute("PRAGMA wal_checkpoint(TRUNCATE)")
            .expect("checkpoint candidate");
        close_connection(candidate_conn).expect("close candidate");
        let candidate_logical = logical_witness(&candidate_path).expect("candidate witness");
        let mut effects = ReviewedSchemaMigrationEffectsReceipt::from(reviewed_effects);
        effects.post_migration_maintenance_completed = true;
        persist_commit_ready_marker(&run_dir, &migration.db_path, &candidate_logical, effects)
            .expect("persist commit-ready marker");

        let marker: CommitReadyMigrationReceipt =
            read_json(&run_dir.join("commit-ready.json")).expect("read marker");
        let failed = FailedMigrationReceipt {
            schema_version: FAILED_SCHEMA.to_string(),
            run_id: marker.run_id.clone(),
            database_path: marker.database_path.clone(),
            plan_token: marker.plan_token.clone(),
            marked_at: marker.marked_at.clone(),
            error: "simulated process failure after namespace installation".to_string(),
            failed_stage: None,
            raw_before: marker.raw_before.clone(),
            logical_before: marker.logical_before.clone(),
            raw_observed_after_failure: None,
            logical_observed_after_failure: None,
        };
        write_json_new(&run_dir.join("failed.json"), &failed).expect("write failed receipt");

        let source_raw = raw_family_witness(&migration.db_path).expect("source raw");
        let candidate_raw = raw_family_witness(&candidate_path).expect("candidate raw");
        move_present_sidecars_new(
            &candidate_path,
            &run_dir.join("maintenance-candidate-sidecars"),
            &candidate_raw,
            "candidate-sidecar-retention",
        )
        .expect("retain candidate sidecars");
        let displaced_dir = run_dir.join("maintenance-displaced");
        ensure_new_directory(&displaced_dir).expect("create displaced directory");
        move_present_sidecars_new(
            &migration.db_path,
            &displaced_dir,
            &source_raw,
            "displace-live-sidecars",
        )
        .expect("retain source sidecars");
        let replacement_lock = migration
            .write_authority
            .lock_database_replacement_candidate(&candidate_path)
            .expect("lock candidate");
        exchange_database_paths(&candidate_path, &migration.db_path)
            .expect("exchange candidate and live main");
        migration
            .write_authority
            .verify_staged_database_recovery_authority(&candidate_path)
            .expect("prove displaced original authority");
        migration
            .write_authority
            .adopt_locked_database_replacement(replacement_lock)
            .expect("adopt installed candidate");
        let displaced_main =
            backup_component_path(&displaced_dir, &migration.db_path, "").expect("displaced main");
        rename_path_no_replace(&candidate_path, &displaced_main)
            .expect("retain original main without running barriers");

        assert!(run_dir.join("commit-ready.json").is_file());
        assert!(
            !run_dir.join("applied.json").exists(),
            "the fixture must stop at the crash boundary before applied receipt publication"
        );

        let beads_dir = migration.beads_dir.clone();
        let db_path = migration.db_path.clone();
        drop(migration);
        let migration = MigrationContext {
            write_authority: Arc::new(
                crate::sync::blocking_database_family_write_lock_with_timeout(
                    &beads_dir,
                    &db_path,
                    Some(1000),
                )
                .expect("reacquire authority after simulated crash"),
            ),
            beads_dir,
            db_path,
        };
        let (applied, resumed_before_dir) = {
            let mut exclusion = exclude_migration_openers(&migration).unwrap();
            resume_commit_ready_migration(&plan_token, &migration, &mut exclusion)
                .expect("resume commit-ready migration")
                .expect("committed generation must materialize applied receipt")
        };
        assert_eq!(resumed_before_dir, before_dir);
        assert!(applied.attested);
        assert!(run_dir.join("applied.json").is_file());
        assert!(
            run_dir.join("failed.json").is_file(),
            "a pre-existing failure receipt must not suppress promotion of the exact live after-state"
        );

        execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id,
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .expect("normal undo after resumed receipt");
        assert_eq!(
            logical_witness(&migration.db_path).expect("restored original witness"),
            original_logical
        );
    }

    #[test]
    fn pre_install_commit_ready_marker_classifies_original_generation_for_retry() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let plan = build_plan(&migration.db_path).expect("build migration plan");
        let forecast = plan.forecast.clone().expect("eligible forecast");
        let plan_token = plan.plan_token.clone().expect("plan token");
        let run_id = allocate_run_id(&migration.beads_dir).expect("allocate run");
        let run_dir = migration_runs_root(&migration.beads_dir).join(&run_id);
        let before_dir = run_dir.join("before");
        ensure_new_directory(&before_dir).expect("create before directory");
        copy_family_to_backup(&migration.db_path, &before_dir, &plan.raw_witness)
            .expect("copy recovery family");
        let marked_at = Utc::now().to_rfc3339();
        let prepared = PreparedMigrationReceipt {
            schema_version: PREPARED_SCHEMA.to_string(),
            run_id: run_id.clone(),
            database_path: plan.database_path,
            plan_token: plan_token.clone(),
            marked_at,
            forecast: forecast.clone(),
            raw_before: plan.raw_witness,
            logical_before: plan.logical_witness.clone(),
        };
        write_json_new(&run_dir.join("prepared.json"), &prepared).expect("write prepared receipt");
        let mut expected_after = plan.logical_witness;
        expected_after.user_version = forecast.to_version;
        expected_after.integrity_check = "ok".to_string();
        persist_commit_ready_marker(
            &run_dir,
            &migration.db_path,
            &expected_after,
            ReviewedSchemaMigrationEffectsReceipt {
                from_version: forecast.from_version,
                to_version: forecast.to_version,
                content_hash_rows_rebuilt: forecast.content_hash_rows_rebuilt,
                gate_result_history_created: forecast.gate_result_history_created,
                prerequisites_column_added: forecast.prerequisites_column_added,
                gate_reporter_columns_added: forecast.gate_reporter_columns_added,
                comment_revisions_added: forecast.comment_revisions_added,
                dependency_type_key_added: forecast.dependency_type_key_added,
                legacy_v15_tables_converted: forecast.legacy_v15_conversion.is_some(),
                schema19_runtime_upgrade: forecast.schema19_runtime_upgrade,
                post_migration_maintenance_completed: true,
            },
        )
        .expect("persist pre-install commit-ready marker");

        let resumed = {
            let mut exclusion = exclude_migration_openers(&migration).unwrap();
            resume_commit_ready_migration(&plan_token, &migration, &mut exclusion)
                .expect("classify interrupted pre-install intent")
        };
        assert!(
            resumed.is_none(),
            "an unchanged original generation must be retried, never called applied"
        );
        assert!(run_dir.join("failed.json").is_file());
        assert!(!run_dir.join("applied.json").exists());
        assert_eq!(
            logical_witness(&migration.db_path).expect("unchanged original witness"),
            prepared.logical_before
        );
    }

    #[test]
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        windows
    ))]
    fn interrupted_preinstall_sidecar_move_restores_exact_receipt_family() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let journal = family_component_path(&migration.db_path, "-journal");
        fs::write(&journal, b"receipt-bound journal bytes").expect("write journal fixture");
        let expected = raw_family_witness(&migration.db_path).expect("expected raw family");
        let run_dir = migration.beads_dir.join("preinstall-sidecar-crash");
        let before_dir = run_dir.join("before");
        let displaced_dir = run_dir.join("maintenance-displaced");
        ensure_new_directory(&before_dir).expect("create before dir");
        copy_family_to_backup(&migration.db_path, &before_dir, &expected)
            .expect("copy exact family");
        ensure_new_directory(&displaced_dir).expect("create displaced dir");
        let displaced_journal =
            backup_component_path(&displaced_dir, &migration.db_path, "-journal")
                .expect("displaced journal path");
        rename_path_no_replace(&journal, &displaced_journal)
            .expect("simulate sidecar move before main exchange");
        assert!(!journal.exists(), "fixture must expose the sidecar gap");

        let restored = restore_interrupted_preinstall_family(
            &migration.db_path,
            &before_dir,
            &displaced_dir,
            &expected,
            &migration.write_authority,
        )
        .expect("reconcile interrupted sidecar move");
        assert_eq!(restored, expected);
        assert_eq!(
            raw_family_witness(&migration.db_path).expect("live exact family"),
            expected
        );
        migration
            .write_authority
            .verify_database_authority()
            .expect("original main remains authoritative");
    }

    #[test]
    fn reviewed_undo_refuses_a_changed_post_migration_database() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let plan = build_plan(&migration.db_path).expect("build plan");
        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan.plan_token.expect("plan token"),
                json: false,
            },
            &migration,
        )
        .expect("apply reviewed migration");

        let run_dir = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .expect("read migration runs")
            .next()
            .expect("one run")
            .expect("run entry")
            .path();
        let run_id = run_dir
            .file_name()
            .and_then(|value| value.to_str())
            .expect("UTF-8 run id")
            .to_string();
        let conn =
            Connection::open(migration.db_path.to_string_lossy().into_owned()).expect("open db");
        conn.execute(
            "UPDATE issues SET title = 'New work after migration' \
             WHERE id = 'bd-schema-rehearsal'",
        )
        .expect("mutate post-migration database");
        close_connection(conn).expect("close changed db");

        let error = execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id,
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .expect_err("undo must refuse newer tracker work");
        assert!(
            error.to_string().contains("live database has changed"),
            "{error}"
        );
        assert!(
            !run_dir.join("undo-prepared.json").exists(),
            "refused undo must not start a recovery state machine"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reviewed_undo_accepts_raw_layout_churn_when_logical_state_is_exact() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp, migration) = reviewed_v14_migration_context();
        let plan = build_plan(&migration.db_path).expect("build plan");
        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan.plan_token.expect("plan token"),
                json: false,
            },
            &migration,
        )
        .expect("apply reviewed migration");
        let run_dir = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .expect("read migration runs")
            .next()
            .expect("one run")
            .expect("run entry")
            .path();
        let run_id = run_dir
            .file_name()
            .and_then(|value| value.to_str())
            .expect("UTF-8 run id")
            .to_string();

        fs::set_permissions(&migration.db_path, fs::Permissions::from_mode(0o640))
            .expect("change only raw file metadata");
        execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id,
                dry_run: true,
                json: false,
            },
            &migration,
        )
        .expect("logical equality must outrank raw layout churn");
        assert_eq!(
            logical_witness(&migration.db_path)
                .expect("post-migration logical witness")
                .user_version,
            crate::storage::schema::CURRENT_SCHEMA_VERSION as u32
        );
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        clippy::type_complexity,
        reason = "the explicit partial-undo state table keeps accepted and refused byte layouts reviewable together"
    )]
    fn undo_component_admission_preserves_partial_quarantine_and_restore_states() {
        let applied_bytes: &[u8] = b"receipt-bound applied sidecar";
        let original_bytes: &[u8] = b"receipt-bound original sidecar";
        let newer_bytes: &[u8] = b"newer unreviewed sidecar";
        let cases: &[(&str, bool, bool, Option<&[u8]>, Option<&[u8]>, Option<bool>)] = &[
            (
                "awaiting quarantine",
                true,
                true,
                Some(applied_bytes),
                None,
                Some(true),
            ),
            (
                "quarantined",
                true,
                true,
                None,
                Some(applied_bytes),
                Some(false),
            ),
            (
                "restored",
                true,
                true,
                Some(original_bytes),
                Some(applied_bytes),
                Some(false),
            ),
            (
                "quarantined without original",
                true,
                false,
                None,
                Some(applied_bytes),
                Some(false),
            ),
            (
                "absent in both generations",
                false,
                false,
                None,
                None,
                Some(false),
            ),
            (
                "original awaits restoration",
                false,
                true,
                None,
                None,
                Some(false),
            ),
            (
                "restored original-only sidecar",
                false,
                true,
                Some(original_bytes),
                None,
                Some(false),
            ),
            ("lost applied sidecar", true, true, None, None, None),
            (
                "newer live sidecar",
                true,
                true,
                Some(newer_bytes),
                None,
                None,
            ),
            (
                "newer live after quarantine",
                true,
                true,
                Some(newer_bytes),
                Some(applied_bytes),
                None,
            ),
            (
                "unrecognized quarantine",
                true,
                true,
                Some(original_bytes),
                Some(newer_bytes),
                None,
            ),
            (
                "original without retained applied",
                true,
                true,
                Some(original_bytes),
                None,
                None,
            ),
            (
                "unexpected duplicate applied",
                true,
                true,
                Some(applied_bytes),
                Some(applied_bytes),
                None,
            ),
            (
                "live sidecar should be absent",
                true,
                false,
                Some(newer_bytes),
                Some(applied_bytes),
                None,
            ),
            (
                "unexpected live component",
                false,
                false,
                Some(newer_bytes),
                None,
                None,
            ),
            (
                "unexpected quarantine component",
                false,
                true,
                Some(original_bytes),
                Some(applied_bytes),
                None,
            ),
        ];
        for &(name, had_applied, had_original, live_bytes, retained_bytes, expected) in cases {
            let temp = TempDir::new().unwrap();
            let applied_dir = temp.path().join("applied");
            let original_dir = temp.path().join("original");
            let live_dir = temp.path().join("live");
            let quarantine = temp.path().join("quarantine");
            for directory in [&applied_dir, &original_dir, &live_dir, &quarantine] {
                fs::create_dir(directory).unwrap();
            }
            let applied_path = applied_dir.join("beads.db");
            let original_path = original_dir.join("beads.db");
            let live_path = live_dir.join("beads.db");
            fs::write(&applied_path, b"applied main").unwrap();
            fs::write(&original_path, b"original main").unwrap();
            fs::write(&live_path, b"live main must remain untouched").unwrap();
            for (path, bytes) in [
                (&applied_path, had_applied.then_some(applied_bytes)),
                (&original_path, had_original.then_some(original_bytes)),
                (&live_path, live_bytes),
            ] {
                if let Some(bytes) = bytes {
                    fs::write(family_component_path(path, "-wal"), bytes).unwrap();
                }
            }
            if let Some(bytes) = retained_bytes {
                fs::write(quarantine.join("beads.db-wal"), bytes).unwrap();
            }
            let applied = raw_family_witness(&applied_path).unwrap();
            let original = raw_family_witness(&original_path).unwrap();
            let live_before = raw_family_witness(&live_path).unwrap();
            let quarantine_before = raw_family_witness(&quarantine.join("beads.db")).unwrap();
            let observed = undo_component_requires_quarantine(
                &live_path,
                &quarantine,
                component_for_suffix(&applied, "-wal").unwrap(),
                &original,
            );
            assert_eq!(
                observed.as_ref().ok().copied(),
                expected,
                "{name}: {observed:?}"
            );
            assert_eq!(
                raw_family_witness(&live_path).unwrap(),
                live_before,
                "{name}"
            );
            assert_eq!(
                raw_family_witness(&quarantine.join("beads.db")).unwrap(),
                quarantine_before,
                "{name}: admission must not move or overwrite evidence"
            );
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    fn resumed_undo_refuses_sidecar_drift_before_staging_or_exchanging_main() {
        for suffix in ["-wal", "-shm", "-journal"] {
            let (_temp, migration) = reviewed_v14_migration_context();
            let run_dir = migration.beads_dir.join("undo-sidecar-admission");
            let before_dir = run_dir.join("before");
            let quarantine = run_dir.join("quarantine");
            let candidate_dir = run_dir.join("candidate");
            for directory in [&before_dir, &quarantine, &candidate_dir] {
                ensure_new_directory(directory).unwrap();
            }
            let original = raw_family_witness(&migration.db_path).unwrap();
            copy_family_to_backup(&migration.db_path, &before_dir, &original).unwrap();
            // This test exercises the byte-level undo install protocol. The
            // immutable source is a real database; distinct applied bytes let
            // us prove the original main was never exchanged on refusal.
            fs::write(&migration.db_path, b"receipt-bound applied main").unwrap();
            let applied = raw_family_witness(&migration.db_path).unwrap();
            fs::write(
                family_component_path(&migration.db_path, suffix),
                b"newer sidecar outside the prepared undo receipt",
            )
            .unwrap();
            let before_refusal = raw_family_witness(&migration.db_path).unwrap();
            let staged = candidate_dir.join("beads.db");

            let mut exclusion = exclude_migration_openers(&migration).unwrap();
            let error = install_undo_restored_main_resuming(
                &migration.db_path,
                &before_dir,
                &staged,
                &quarantine,
                &applied,
                &original,
                &migration.write_authority,
                &mut exclusion,
            )
            .expect_err("every unreviewed sidecar must refuse before changing the main");
            assert!(error.to_string().contains(suffix), "{suffix}: {error}");
            assert_eq!(
                raw_family_witness(&migration.db_path).unwrap(),
                before_refusal,
                "{suffix}: refusal must preserve the entire newer family"
            );
            assert!(!staged.exists(), "{suffix}: no restore may be staged");
            assert!(
                !quarantine.join("beads.db").exists(),
                "{suffix}: no main may be displaced"
            );
            verify_backup_family(&migration.db_path, &before_dir, &original).unwrap();
            migration
                .write_authority
                .verify_database_authority()
                .unwrap();
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    mod prepared_undo_preservation {
        use super::*;
        use std::collections::BTreeMap;
        use std::os::unix::fs::MetadataExt;

        struct Fixture {
            _temp: TempDir,
            migration: MigrationContext,
            run_dir: PathBuf,
            applied: AppliedMigrationReceipt,
            receipt: UndoReceipt,
            historical_forecast: MigrationForecast,
        }

        impl Fixture {
            fn new() -> Self {
                let (temp, migration) =
                    reviewed_v14_migration_context_with_database_name("custom.tracker.sqlite");
                let plan = build_plan(&migration.db_path).unwrap();
                execute_apply(
                    &DoctorMigrateSchemaApplyArgs {
                        plan_token: plan.plan_token.unwrap(),
                        json: false,
                    },
                    &migration,
                )
                .unwrap();
                let run_dir = fs::read_dir(migration_runs_root(&migration.beads_dir))
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap()
                    .path();
                let applied_path = run_dir.join("applied.json");
                let applied: AppliedMigrationReceipt = read_json(&applied_path).unwrap();

                // Retain real WAL frames and SHM without changing the applied
                // logical state, so partial moves must reconstruct a family.
                let mut connection =
                    Connection::open(migration.db_path.to_string_lossy().into_owned()).unwrap();
                connection.execute("PRAGMA journal_mode=WAL").unwrap();
                connection.execute("PRAGMA wal_autocheckpoint=0").unwrap();
                connection
                    .execute("UPDATE issues SET title='Temporary WAL proof state'")
                    .unwrap();
                connection
                    .execute("UPDATE issues SET title='Schema rehearsal'")
                    .unwrap();
                connection.close_without_checkpoint_in_place().unwrap();
                drop(connection);
                let logical = with_migration_read_snapshot(&migration.db_path, |snapshot, _| {
                    logical_witness(snapshot)
                })
                .unwrap();
                assert_eq!(Some(&logical), applied.logical_after.as_ref());
                let raw = raw_family_witness(&migration.db_path).unwrap();
                for suffix in ["-wal", "-shm"] {
                    assert!(component_for_suffix(&raw, suffix).unwrap().present);
                }
                assert!(component_for_suffix(&raw, "-wal").unwrap().length.unwrap() > 32);
                let receipt = UndoReceipt {
                    schema_version: UNDO_SCHEMA.to_owned(),
                    run_id: applied.run_id.clone(),
                    dry_run: false,
                    database_path: migration.db_path.display().to_string(),
                    quarantine_path: run_dir
                        .join("undo-quarantine/undo-preservation-fixture")
                        .display()
                        .to_string(),
                    applied_receipt_sha256: file_sha256(&applied_path).unwrap(),
                    raw_expected_before: applied.raw_before.clone(),
                    logical_expected_before: applied.logical_before.clone(),
                    raw_live_before_undo: raw,
                    logical_live_before_undo: Some(logical),
                    raw_restored: None,
                    logical_restored: None,
                };
                let mut historical_forecast = applied.forecast.clone();
                historical_forecast.application_id = None;
                Self {
                    _temp: temp,
                    migration,
                    run_dir,
                    applied,
                    receipt,
                    historical_forecast,
                }
            }

            fn files(&self) -> BTreeMap<PathBuf, (u64, u64, Vec<u8>)> {
                let mut files = BTreeMap::new();
                let mut directories = vec![self.migration.beads_dir.clone()];
                while let Some(directory) = directories.pop() {
                    for entry in fs::read_dir(directory).unwrap() {
                        let path = entry.unwrap().path();
                        let metadata = fs::symlink_metadata(&path).unwrap();
                        if metadata.is_dir() {
                            directories.push(path);
                        } else {
                            assert!(metadata.is_file());
                            let bytes = fs::read(&path).unwrap();
                            files.insert(path, (metadata.dev(), metadata.ino(), bytes));
                        }
                    }
                }
                files
            }

            fn verify(&self) -> Result<()> {
                let before = self.files();
                let result = verify_prepared_undo_preservation(
                    &self.migration.db_path,
                    &self.run_dir,
                    &self.receipt,
                    &self.historical_forecast,
                );
                assert_eq!(
                    self.files(),
                    before,
                    "proof must preserve every original file"
                );
                result
            }
        }

        #[test]
        fn prepared_undo_reconstructs_each_partial_applied_family() {
            let fixture = Fixture::new();
            fixture.verify().unwrap();
            let db = &fixture.migration.db_path;
            let quarantine = validate_quarantine_path(&fixture.receipt, &fixture.run_dir).unwrap();
            ensure_new_directory(&quarantine).unwrap();
            let candidate_dir = fixture.run_dir.join("undo-restored-candidate");
            ensure_new_directory(&candidate_dir).unwrap();
            let candidate = backup_component_path(&candidate_dir, db, "").unwrap();
            let before_dir = fixture.run_dir.join("before");
            let before_main = backup_component_path(&before_dir, db, "").unwrap();
            copy_regular_file_new(&before_main, &candidate, None).unwrap();

            // Immediately after exchange the applied main still occupies the
            // candidate name, while both applied sidecars retain live names.
            exchange_database_paths(&candidate, db).unwrap();
            fixture.verify().unwrap();
            rename_path_no_replace(
                &candidate,
                &backup_component_path(&quarantine, db, "").unwrap(),
            )
            .unwrap();
            fixture.verify().unwrap();
            for component in fixture
                .receipt
                .raw_live_before_undo
                .components
                .iter()
                .filter(|component| component.present && !component.suffix.is_empty())
            {
                rename_path_no_replace(
                    &family_component_path(db, &component.suffix),
                    &backup_component_path(&quarantine, db, &component.suffix).unwrap(),
                )
                .unwrap();
                fixture.verify().unwrap();
            }
            restore_backup_family_resuming(db, &before_dir, &fixture.applied.raw_before).unwrap();
            fixture.verify().unwrap();
        }

        #[test]
        fn prepared_undo_requires_every_receipt_bound_component() {
            let mut fixture = Fixture::new();
            let db = fixture.migration.db_path.clone();
            // Also require an explicitly witnessed cold rollback journal.
            fs::write(family_component_path(&db, "-journal"), b"").unwrap();
            fixture.receipt.raw_live_before_undo = raw_family_witness(&db).unwrap();
            for suffix in FAMILY_SUFFIXES {
                let live = family_component_path(&db, suffix);
                let retained = fixture.run_dir.join(format!("unbound-component{suffix}"));
                rename_path_no_replace(&live, &retained).unwrap();
                let missing = fixture
                    .verify()
                    .expect_err("every present component is required");
                assert!(
                    missing
                        .to_string()
                        .contains("receipt-bound applied component")
                );

                fs::write(&live, b"bytes outside the prepared undo receipt").unwrap();
                let changed = fixture
                    .verify()
                    .expect_err("unreviewed bytes are not proof");
                assert!(
                    changed
                        .to_string()
                        .contains("receipt-bound applied component")
                );
                let mismatch = fixture
                    .run_dir
                    .join(format!("mismatched-component{suffix}"));
                rename_path_no_replace(&live, &mismatch).unwrap();
                rename_path_no_replace(&retained, &live).unwrap();
            }
        }

        #[test]
        fn prepared_undo_rechecks_the_recorded_applied_logical_state() {
            let mut fixture = Fixture::new();
            fixture
                .receipt
                .logical_live_before_undo
                .as_mut()
                .unwrap()
                .contents_sha256 = "0".repeat(64);
            let error = fixture
                .verify()
                .expect_err("raw bytes cannot excuse a false logical proof");
            assert!(
                error.to_string().contains("recorded logical state"),
                "{error}"
            );
        }

        #[test]
        fn historical_prepared_undo_refuses_a_changed_application_id() {
            let mut fixture = Fixture::new();
            fixture.verify().unwrap();
            let connection =
                Connection::open(fixture.migration.db_path.to_string_lossy().into_owned()).unwrap();
            connection
                .execute("PRAGMA application_id = 987654321")
                .unwrap();
            close_connection(connection).unwrap();
            let logical =
                with_migration_read_snapshot(&fixture.migration.db_path, |snapshot, _| {
                    logical_witness(snapshot)
                })
                .unwrap();
            assert_eq!(
                Some(&logical),
                fixture.applied.logical_after.as_ref(),
                "the historical generic witness does not include application_id"
            );
            fixture.receipt.raw_live_before_undo =
                raw_family_witness(&fixture.migration.db_path).unwrap();
            fixture.receipt.logical_live_before_undo = Some(logical);
            let args = DoctorMigrateSchemaUndoArgs {
                run_id: fixture.receipt.run_id.clone(),
                dry_run: false,
                json: false,
            };
            validate_prepared_undo_receipt(
                &fixture.receipt,
                &args,
                &fixture.migration,
                &fixture.run_dir,
                &fixture.receipt.applied_receipt_sha256,
                &fixture.applied,
            )
            .expect("historical receipt validation alone accepts this changed identifier");
            let error = fixture
                .verify()
                .expect_err("resume must preserve newer header state");
            assert!(
                error.to_string().contains("application_id changed"),
                "{error}"
            );
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        windows
    ))]
    mod atomic_restore_copy {
        use super::*;

        fn copy_prefix_then_fail(source: &mut File, target: &mut File) -> std::io::Result<u64> {
            std::io::copy(&mut source.take(64), target)?;
            Err(std::io::Error::other("injected interrupted restore copy"))
        }

        fn staging_files(destination: &Path) -> Vec<PathBuf> {
            let prefix = format!(
                ".{}.restore-",
                destination.file_name().unwrap().to_string_lossy()
            );
            let mut files: Vec<_> = fs::read_dir(destination.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(&prefix)
                })
                .collect();
            files.sort();
            files
        }

        #[test]
        fn failed_or_short_restore_copy_never_publishes_a_partial_component() {
            let temp = TempDir::new().unwrap();
            let source = temp.path().join("before.db");
            let original = b"receipt-bound original bytes".repeat(16);
            fs::write(&source, &original).unwrap();
            set_file_permissions(&source, Some(0o440)).unwrap();
            let expected = raw_family_witness(&source).unwrap();
            let component = component_for_suffix(&expected, "").unwrap();

            for io_failure in [true, false] {
                let destination = temp.path().join(format!("restored-{io_failure}.db"));
                let error = copy_verified_restore_component_with_copy(
                    &source,
                    &destination,
                    component,
                    |source, target| {
                        if io_failure {
                            copy_prefix_then_fail(source, target)
                        } else {
                            std::io::copy(&mut source.take(64), target)
                        }
                    },
                )
                .expect_err("an I/O error or short successful copy cannot publish a restore");
                assert!(
                    error.to_string().contains(if io_failure {
                        "injected interrupted restore copy"
                    } else {
                        "does not match its receipt"
                    }),
                    "{error}"
                );
                assert!(!destination.exists());
                assert_eq!(raw_family_witness(&source).unwrap(), expected);
                let evidence = staging_files(&destination);
                assert_eq!(evidence.len(), 1);
                assert_eq!(fs::read(&evidence[0]).unwrap(), original[..64]);

                copy_verified_restore_component_new(&source, &destination, component)
                    .expect("retry must ignore retained incomplete staging evidence");
                assert_eq!(fs::read(&destination).unwrap(), original);
                assert_eq!(
                    unix_file_mode(&fs::metadata(&destination).unwrap()),
                    component.unix_mode,
                    "the recorded read-only mode must be durable before publication"
                );
                assert_eq!(staging_files(&destination), evidence);
                assert_eq!(fs::read(&evidence[0]).unwrap(), original[..64]);
                assert_eq!(raw_family_witness(&source).unwrap(), expected);
            }
        }

        #[test]
        fn verified_restore_copy_never_overwrites_a_competing_destination() {
            let temp = TempDir::new().unwrap();
            let source = temp.path().join("before.db");
            let destination = temp.path().join("restored.db-wal");
            let original = b"complete receipt-bound original component";
            let competing = b"unrecognized work appearing during restoration";
            fs::write(&source, original).unwrap();
            let expected = raw_family_witness(&source).unwrap();
            let component = component_for_suffix(&expected, "").unwrap();
            let error = copy_verified_restore_component_with_copy(
                &source,
                &destination,
                component,
                |source, target| {
                    let copied = std::io::copy(source, target)?;
                    fs::write(&destination, competing)?;
                    Ok(copied)
                },
            )
            .expect_err("a complete staged restore cannot overwrite a foreign final name");
            assert!(matches!(error, BeadsError::SyncConflict { .. }));
            assert_eq!(fs::read(&destination).unwrap(), competing);
            assert_eq!(raw_family_witness(&source).unwrap(), expected);
            let evidence = staging_files(&destination);
            assert_eq!(evidence.len(), 1);
            assert_eq!(fs::read(&evidence[0]).unwrap(), original);
        }

        #[test]
        fn preinstall_backup_copy_retries_after_interrupted_staging() {
            let (_temp, migration) = reviewed_v14_migration_context();
            let journal = family_component_path(&migration.db_path, "-journal");
            let original = b"receipt-bound original journal bytes".repeat(8);
            fs::write(&journal, &original).unwrap();
            let expected = raw_family_witness(&migration.db_path).unwrap();
            let run_dir = migration.beads_dir.join("interrupted-preinstall-copy");
            let before_dir = run_dir.join("before");
            let displaced_dir = run_dir.join("maintenance-displaced");
            ensure_new_directory(&before_dir).unwrap();
            ensure_new_directory(&displaced_dir).unwrap();
            copy_family_to_backup(&migration.db_path, &before_dir, &expected).unwrap();
            let before_main = backup_component_path(&before_dir, &migration.db_path, "").unwrap();
            let backup_before = raw_family_witness(&before_main).unwrap();
            let backup_journal =
                backup_component_path(&before_dir, &migration.db_path, "-journal").unwrap();
            let displaced_journal =
                backup_component_path(&displaced_dir, &migration.db_path, "-journal").unwrap();
            rename_path_no_replace(&journal, &displaced_journal).unwrap();
            let rewritten = b"retained engine-rewritten sidecar evidence";
            fs::write(&displaced_journal, rewritten).unwrap();

            copy_verified_restore_component_with_copy(
                &backup_journal,
                &journal,
                component_for_suffix(&expected, "-journal").unwrap(),
                copy_prefix_then_fail,
            )
            .expect_err("interrupt the fallback copy before publication");
            assert!(!journal.exists());
            let evidence = staging_files(&journal);
            assert_eq!(evidence.len(), 1);

            let restored = restore_interrupted_preinstall_family(
                &migration.db_path,
                &before_dir,
                &displaced_dir,
                &expected,
                &migration.write_authority,
            )
            .expect("preinstall retry must recover from the immutable backup");
            assert_eq!(restored, expected);
            assert_eq!(raw_family_witness(&before_main).unwrap(), backup_before);
            assert_eq!(fs::read(&displaced_journal).unwrap(), rewritten);
            assert_eq!(staging_files(&journal), evidence);
            assert_eq!(fs::read(&evidence[0]).unwrap(), original[..64]);
            migration
                .write_authority
                .verify_database_authority()
                .unwrap();
        }

        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        fn history_and_config(db: &Path) -> (LegacyTableProjection, LegacyTableProjection) {
            with_migration_read_snapshot(db, |snapshot, _| {
                with_preservation_snapshot(snapshot, |connection| {
                    Ok((
                        legacy_table_projection(connection, "events", false, false, false, false)?,
                        legacy_table_projection(connection, "config", false, false, false, false)?,
                    ))
                })
            })
            .unwrap()
        }

        #[test]
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        #[allow(
            clippy::too_many_lines,
            reason = "one authentic release upgrade proves both torn-copy undo boundaries and their shared restart"
        )]
        fn schema19_undo_resumes_after_interrupted_main_and_wal_copy() {
            const CONFIG_VALUE: &str = "WAL-only config preserved across interrupted undo";
            let temp = TempDir::new().unwrap();
            let beads_dir = temp.path().join(".beads");
            fs::create_dir(&beads_dir).unwrap();
            let db_path = beads_dir.join("beads.db");
            let fixture = include_bytes!(
                "../../../../tests/fixtures/schema_migration/schema19_v076_workflows.db.gz"
            );
            let mut released = Vec::new();
            flate2::read::GzDecoder::new(&fixture[..])
                .read_to_end(&mut released)
                .unwrap();
            fs::write(&db_path, released).unwrap();
            let mut connection = Connection::open(db_path.to_string_lossy().into_owned()).unwrap();
            connection.execute("PRAGMA journal_mode=WAL").unwrap();
            connection.execute("PRAGMA wal_autocheckpoint=0").unwrap();
            connection
                .execute(&format!(
                    "INSERT INTO config (key, value) VALUES ('undo_copy_sentinel', '{CONFIG_VALUE}')"
                ))
                .unwrap();
            connection.close_without_checkpoint_in_place().unwrap();
            drop(connection);
            let migration = MigrationContext {
                write_authority: Arc::new(
                    crate::sync::blocking_database_family_write_lock_with_timeout(
                        &beads_dir,
                        &db_path,
                        Some(1000),
                    )
                    .unwrap(),
                ),
                beads_dir,
                db_path,
            };
            let plan = build_observational_plan(&migration.db_path).unwrap();
            assert_eq!(
                (plan.from_version, plan.to_version),
                (19, u32::try_from(CURRENT_SCHEMA_VERSION).unwrap())
            );
            let original = plan.raw_witness.clone();
            let original_wal = component_for_suffix(&original, "-wal").unwrap();
            assert!(original_wal.length.unwrap() > 64);
            let wal = family_component_path(&migration.db_path, "-wal");
            assert!(
                fs::read(&wal)
                    .unwrap()
                    .windows(CONFIG_VALUE.len())
                    .any(|bytes| bytes == CONFIG_VALUE.as_bytes())
            );
            assert!(
                !fs::read(&migration.db_path)
                    .unwrap()
                    .windows(CONFIG_VALUE.len())
                    .any(|bytes| bytes == CONFIG_VALUE.as_bytes()),
                "the configuration record must require restoration of the original WAL"
            );
            let authoritative = history_and_config(&migration.db_path);
            assert_eq!(authoritative.0.table.row_count, 23);
            assert_eq!(authoritative.1.table.row_count, 2);
            assert!(!migration.beads_dir.join("issues.jsonl").exists());
            let (applied, before_dir) =
                apply_with_plan_token(plan.plan_token.as_deref().unwrap(), &migration).unwrap();
            let run_dir = migration_runs_root(&migration.beads_dir).join(&applied.run_id);
            let before_main = backup_component_path(&before_dir, &migration.db_path, "").unwrap();
            let backup_before = raw_family_witness(&before_main).unwrap();
            let args = DoctorMigrateSchemaUndoArgs {
                run_id: applied.run_id.clone(),
                dry_run: false,
                json: false,
            };
            let mut receipt =
                build_undo_preview(&args, &migration.beads_dir, &migration.db_path).unwrap();
            receipt.dry_run = false;
            let quarantine = validate_quarantine_path(&receipt, &run_dir).unwrap();
            ensure_directory(quarantine.parent().unwrap()).unwrap();
            write_json_new(&run_dir.join("undo-prepared.json"), &receipt).unwrap();
            ensure_new_directory(&quarantine).unwrap();
            let candidate_dir = run_dir.join("undo-restored-candidate");
            ensure_new_directory(&candidate_dir).unwrap();
            let candidate = backup_component_path(&candidate_dir, &migration.db_path, "").unwrap();

            copy_verified_restore_component_with_copy(
                &before_main,
                &candidate,
                component_for_suffix(&original, "").unwrap(),
                copy_prefix_then_fail,
            )
            .expect_err("interrupt original main staging before exchange");
            assert!(!candidate.exists());
            let main_evidence = staging_files(&candidate);
            assert_eq!(main_evidence.len(), 1);
            let main_prefix = fs::read(&main_evidence[0]).unwrap();
            assert_eq!(main_prefix.len(), 64);
            assert_eq!(raw_family_witness(&before_main).unwrap(), backup_before);

            let mut exclusion = exclude_migration_openers(&migration).unwrap();
            let quarantined_guard = install_undo_restored_main_resuming(
                &migration.db_path,
                &before_dir,
                &candidate,
                &quarantine,
                &receipt.raw_live_before_undo,
                &original,
                &migration.write_authority,
                &mut exclusion,
            )
            .expect("retry stages and exchanges the complete original main");
            quarantine_live_family_resuming(
                &migration.db_path,
                &quarantine,
                &receipt.raw_live_before_undo,
                &original,
            )
            .unwrap();
            assert!(!wal.exists());
            let backup_wal =
                backup_component_path(&before_dir, &migration.db_path, "-wal").unwrap();
            copy_verified_restore_component_with_copy(
                &backup_wal,
                &wal,
                original_wal,
                copy_prefix_then_fail,
            )
            .expect_err("interrupt original WAL restoration after the main exchange");
            assert!(
                !wal.exists(),
                "a partial WAL must never occupy the live name"
            );
            let wal_evidence = staging_files(&wal);
            assert_eq!(wal_evidence.len(), 1);
            let wal_prefix = fs::read(&wal_evidence[0]).unwrap();
            assert_eq!(wal_prefix.len(), 64);
            assert_eq!(raw_family_witness(&before_main).unwrap(), backup_before);
            assert!(
                refuse_incomplete_database_transition(&migration.beads_dir, &migration.db_path)
                    .is_err()
            );

            // Drop every in-process authority to reproduce a restart with the
            // original main live, the applied family quarantined, and only
            // retained staging prefixes from the two interrupted copies.
            drop(quarantined_guard);
            drop(exclusion);
            let beads_dir = migration.beads_dir.clone();
            let db_path = migration.db_path.clone();
            drop(migration);
            let migration = MigrationContext {
                write_authority: Arc::new(
                    crate::sync::blocking_database_family_write_lock_with_timeout(
                        &beads_dir,
                        &db_path,
                        Some(1000),
                    )
                    .unwrap(),
                ),
                beads_dir,
                db_path,
            };
            execute_undo(&args, &migration)
                .expect("normal undo must finish after both torn copies");
            assert_eq!(raw_family_witness(&migration.db_path).unwrap(), original);
            assert_eq!(raw_family_witness(&before_main).unwrap(), backup_before);
            assert_eq!(history_and_config(&migration.db_path), authoritative);
            assert_eq!(
                with_migration_read_snapshot(&migration.db_path, |snapshot, _| logical_witness(
                    snapshot
                ))
                .unwrap(),
                plan.logical_witness,
                "all original issue, history, configuration, and related-table state must return"
            );
            assert_eq!(fs::read(&main_evidence[0]).unwrap(), main_prefix);
            assert_eq!(fs::read(&wal_evidence[0]).unwrap(), wal_prefix);
            verify_backup_family(
                &migration.db_path,
                &quarantine,
                &receipt.raw_live_before_undo,
            )
            .unwrap();
            assert!(run_dir.join("undone.json").is_file());
            refuse_incomplete_database_transition(&migration.beads_dir, &migration.db_path)
                .unwrap();
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    fn reviewed_undo_resumes_after_partial_quarantine() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let original = build_plan(&migration.db_path)
            .expect("build plan")
            .logical_witness;
        let plan = build_plan(&migration.db_path).expect("build plan");
        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan.plan_token.expect("plan token"),
                json: false,
            },
            &migration,
        )
        .expect("apply reviewed migration");

        let run_dir = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .expect("read migration runs")
            .next()
            .expect("one run")
            .expect("run entry")
            .path();
        let run_id = run_dir
            .file_name()
            .and_then(|value| value.to_str())
            .expect("UTF-8 run id")
            .to_string();
        let applied_path = run_dir.join("applied.json");
        let applied: AppliedMigrationReceipt =
            read_json(&applied_path).expect("read applied receipt");
        let logical_live = logical_witness(&migration.db_path).expect("logical live state");
        let raw_live = raw_family_witness(&migration.db_path).expect("raw live state");
        let quarantine_dir = run_dir.join("undo-quarantine/undo-resume-fixture");
        let receipt = UndoReceipt {
            schema_version: UNDO_SCHEMA.to_string(),
            run_id: run_id.clone(),
            dry_run: false,
            database_path: migration.db_path.display().to_string(),
            quarantine_path: quarantine_dir.display().to_string(),
            applied_receipt_sha256: file_sha256(&applied_path).expect("applied hash"),
            raw_expected_before: applied.raw_before.clone(),
            logical_expected_before: applied.logical_before.clone(),
            raw_live_before_undo: raw_live,
            logical_live_before_undo: Some(logical_live),
            raw_restored: None,
            logical_restored: None,
        };
        ensure_directory(quarantine_dir.parent().expect("quarantine parent"))
            .expect("create quarantine parent");
        write_json_new(&run_dir.join("undo-prepared.json"), &receipt).expect("write prepared undo");
        ensure_new_directory(&quarantine_dir).expect("create quarantine");

        let restored_candidate_dir = run_dir.join("undo-restored-candidate");
        ensure_directory(&restored_candidate_dir).expect("create restore candidate dir");
        let restored_candidate =
            backup_component_path(&restored_candidate_dir, &migration.db_path, "")
                .expect("restored candidate path");
        let before_main = backup_component_path(&run_dir.join("before"), &migration.db_path, "")
            .expect("before main");
        let restored_main = component_for_suffix(&applied.raw_before, "").expect("main witness");
        copy_regular_file_new(&before_main, &restored_candidate, restored_main.unix_mode)
            .expect("stage restored main");
        exchange_database_paths(&restored_candidate, &migration.db_path)
            .expect("simulate atomic undo exchange before quarantine retention");

        let beads_dir = migration.beads_dir.clone();
        let db_path = migration.db_path.clone();
        drop(migration);
        let migration = MigrationContext {
            write_authority: Arc::new(
                crate::sync::blocking_database_family_write_lock_with_timeout(
                    &beads_dir,
                    &db_path,
                    Some(1000),
                )
                .expect("reacquire authority after simulated undo crash"),
            ),
            beads_dir,
            db_path,
        };

        execute_undo(
            &DoctorMigrateSchemaUndoArgs {
                run_id,
                dry_run: false,
                json: false,
            },
            &migration,
        )
        .expect("resume interrupted undo");
        assert_eq!(
            logical_witness(&migration.db_path).expect("restored logical state"),
            original
        );
        assert!(run_dir.join("undone.json").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn migration_recovery_artifacts_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let (_temp, migration) = reviewed_v14_migration_context();
        let plan = build_plan(&migration.db_path).expect("build plan");
        execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan.plan_token.expect("plan token"),
                json: false,
            },
            &migration,
        )
        .expect("apply reviewed migration");
        let run_dir = fs::read_dir(migration_runs_root(&migration.beads_dir))
            .expect("read migration runs")
            .next()
            .expect("one run")
            .expect("run entry")
            .path();
        for directory in [
            &migration.beads_dir.join(".br_recovery"),
            &migration_runs_root(&migration.beads_dir),
            &run_dir,
            &run_dir.join("before"),
        ] {
            assert_eq!(
                fs::metadata(directory)
                    .expect("artifact directory metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        for file in [
            run_dir.join("prepared.json"),
            run_dir.join("applied.json"),
            run_dir.join("before/beads.db"),
        ] {
            assert_eq!(
                fs::metadata(file)
                    .expect("artifact file metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn contention_retry_recovers_after_transient_sharing_conflicts() {
        let sleeps = std::cell::RefCell::new(Vec::new());
        let attempts = std::cell::Cell::new(0_u32);
        retry_through_file_contention(
            "candidate-sidecar-retention",
            Path::new("candidate.db-wal"),
            Path::new("retained.db-wal"),
            |delay| sleeps.borrow_mut().push(delay),
            |_error| true,
            || {
                let attempt = attempts.get();
                attempts.set(attempt + 1);
                if attempt < 2 {
                    Err(BeadsError::Io(std::io::Error::other(
                        "injected transient sharing conflict",
                    )))
                } else {
                    Ok(())
                }
            },
        )
        .expect("the attempt after the transient conflicts clear must succeed");
        assert_eq!(attempts.get(), 3, "two failures then one success");
        assert_eq!(
            sleeps.borrow().as_slice(),
            &[
                FILE_CONTENTION_RETRY_STEP,
                FILE_CONTENTION_RETRY_STEP.saturating_mul(2),
            ],
            "backoff must grow linearly with the attempt number"
        );
    }

    #[test]
    fn contention_retry_exhaustion_names_stage_and_both_paths() {
        let sleeps = std::cell::Cell::new(0_u32);
        let attempts = std::cell::Cell::new(0_u32);
        let error = retry_through_file_contention(
            "install-rename-candidate-to-live",
            Path::new("pinned-source.db"),
            Path::new("blocked-destination.db"),
            |_delay| sleeps.set(sleeps.get() + 1),
            |_error| true,
            || {
                attempts.set(attempts.get() + 1);
                Err(BeadsError::Io(std::io::Error::other(
                    "injected persistent sharing conflict",
                )))
            },
        )
        .expect_err("a persistent sharing conflict must exhaust the retry budget");
        assert_eq!(attempts.get(), FILE_CONTENTION_RETRY_ATTEMPTS);
        assert_eq!(
            sleeps.get(),
            FILE_CONTENTION_RETRY_ATTEMPTS - 1,
            "no sleep may follow the final attempt"
        );
        let message = error.to_string();
        for needle in [
            "install-rename-candidate-to-live",
            "pinned-source.db",
            "blocked-destination.db",
            "injected persistent sharing conflict",
        ] {
            assert!(
                message.contains(needle),
                "exhaustion error must name {needle}: {message}"
            );
        }
    }

    #[test]
    fn non_contention_rename_errors_pass_through_without_retry() {
        let attempts = std::cell::Cell::new(0_u32);
        let error = retry_through_file_contention(
            "displace-live-sidecars",
            Path::new("source.db-journal"),
            Path::new("destination.db-journal"),
            |_delay| panic!("a non-contention error must never sleep"),
            // The real classifier: non-Io errors are never contention, and on
            // non-Windows platforms nothing is, so behavior stays byte-identical.
            is_windows_file_contention,
            || {
                attempts.set(attempts.get() + 1);
                Err(BeadsError::internal("hard rename failure"))
            },
        )
        .expect_err("a non-contention error must surface unchanged");
        assert_eq!(attempts.get(), 1, "no retry may follow a hard failure");
        assert!(
            error.to_string().contains("hard rename failure"),
            "the causal error must pass through unchanged: {error}"
        );
    }

    #[test]
    fn failed_receipt_stage_marker_is_additive_and_optional() {
        let witness = LogicalDatabaseWitness {
            user_version: 14,
            integrity_check: "ok".to_string(),
            schema_sha256: String::new(),
            contents_sha256: String::new(),
            tables: Vec::new(),
        };
        let mut receipt = FailedMigrationReceipt {
            schema_version: FAILED_SCHEMA.to_string(),
            run_id: "run".to_string(),
            database_path: "beads.db".to_string(),
            plan_token: "token".to_string(),
            marked_at: "2026-08-25T00:00:00Z".to_string(),
            error: "boom".to_string(),
            failed_stage: None,
            raw_before: RawFamilyWitness {
                components: Vec::new(),
            },
            logical_before: witness,
            raw_observed_after_failure: None,
            logical_observed_after_failure: None,
        };
        let without_stage = serde_json::to_string(&receipt).expect("serialize stage-less receipt");
        assert!(
            !without_stage.contains("failed_stage"),
            "an absent stage must not change the receipt encoding: {without_stage}"
        );
        let decoded: FailedMigrationReceipt =
            serde_json::from_str(&without_stage).expect("pre-marker receipts must deserialize");
        assert_eq!(decoded.failed_stage, None);

        receipt.failed_stage = Some("candidate-sidecar-retention".to_string());
        let with_stage = serde_json::to_string(&receipt).expect("serialize staged receipt");
        assert!(
            with_stage.contains("\"failed_stage\":\"candidate-sidecar-retention\""),
            "a recorded stage must round-trip: {with_stage}"
        );
    }

    #[test]
    fn maintenance_failure_records_the_stage_that_was_in_progress() {
        let (_temp, migration) = reviewed_v14_migration_context();
        let plan = build_plan(&migration.db_path).expect("build plan");
        let forecast = plan.forecast.clone().expect("eligible forecast");
        let run_id = allocate_run_id(&migration.beads_dir).expect("allocate run");
        let run_dir = migration_runs_root(&migration.beads_dir).join(&run_id);
        let marked_at = Utc::now().to_rfc3339();
        let prepared = PreparedMigrationReceipt {
            schema_version: PREPARED_SCHEMA.to_string(),
            run_id: run_id.clone(),
            database_path: plan.database_path,
            plan_token: plan.plan_token.expect("plan token"),
            marked_at: marked_at.clone(),
            forecast: forecast.clone(),
            raw_before: plan.raw_witness,
            logical_before: plan.logical_witness,
        };
        write_json_new(&run_dir.join("prepared.json"), &prepared).expect("write prepared receipt");
        // The retained `before/` family is part of the prepared state the real
        // pipeline lays down before it applies anything (see the prepare path),
        // and `vacuum-candidate` verifies it to build its private VACUUM source.
        // Without it the run fails at `vacuum-candidate` and never reaches the
        // stage this test is about.
        let before_dir = run_dir.join("before");
        ensure_new_directory(&before_dir).expect("create before backup dir");
        copy_family_to_backup(&migration.db_path, &before_dir, &prepared.raw_before)
            .expect("retain the before family");
        verify_backup_family(&migration.db_path, &before_dir, &prepared.raw_before)
            .expect("verify the retained before family");
        // Occupy the marker path so the pipeline fails exactly when it tries
        // to persist the commit-ready marker: the candidate is fully built and
        // attested, and no earlier stage has any reason to fail.
        fs::write(run_dir.join("commit-ready.json"), b"{}").expect("occupy marker path");

        let mut failed_stage = None;
        let mut exclusion = exclude_migration_openers(&migration).unwrap();
        run_post_migration_maintenance(
            &migration.db_path,
            &forecast,
            &marked_at,
            &run_dir,
            &prepared.raw_before,
            &migration.write_authority,
            &mut failed_stage,
            &mut exclusion,
        )
        .expect_err("an occupied commit-ready marker path must fail the pipeline");
        assert_eq!(
            failed_stage.as_deref(),
            Some("commit-ready-marker"),
            "the marker must name the stage that was in progress"
        );
    }

    #[cfg(unix)]
    #[test]
    fn forced_apply_failure_records_failed_stage_in_failure_receipt() {
        // The live database name itself fits within the usual Unix NAME_MAX,
        // while the run-id-bearing VACUUM candidate name does not.  This
        // forces the candidate stage to fail even for root, unlike directory
        // mode-bit tests whose write restriction root legitimately bypasses.
        let database_name = format!("{}.db", "b".repeat(226));
        let (_temp, migration) = reviewed_v14_migration_context_with_database_name(&database_name);
        let plan = build_plan(&migration.db_path).expect("build plan");
        let runs_root = migration_runs_root(&migration.beads_dir);
        let result = execute_apply(
            &DoctorMigrateSchemaApplyArgs {
                plan_token: plan.plan_token.expect("plan token"),
                json: false,
            },
            &migration,
        );
        result.expect_err("an overlong VACUUM candidate name must fail the apply");

        let run_dir = fs::read_dir(&runs_root)
            .expect("read migration runs")
            .next()
            .expect("one run")
            .expect("run entry")
            .path();
        let failed: FailedMigrationReceipt =
            read_json(&run_dir.join("failed.json")).expect("read failure receipt");
        assert_eq!(
            failed.failed_stage.as_deref(),
            Some("vacuum-candidate"),
            "the receipt must pinpoint the stage that could not proceed"
        );
        assert!(
            !run_dir.join("maintenance-candidate-sidecars").exists(),
            "the failure precedes candidate sidecar retention"
        );
    }
}
