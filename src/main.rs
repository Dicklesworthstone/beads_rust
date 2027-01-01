use beads_rust::cli::commands;
use beads_rust::cli::commands::doctor_subsystems::schema_migration::{
    refuse_incomplete_database_transition, with_database_transition_observation,
};
use beads_rust::cli::{Cli, Commands, OutputFormat, command_requests_robot_json};
use beads_rust::config;
use beads_rust::logging::init_logging;
use beads_rust::output::OutputContext;
use beads_rust::sync::{
    auto_import_if_stale, auto_import_probe, auto_import_probe_refreshing_witnesses,
};
use beads_rust::{BeadsError, Result, StructuredError};
use clap::{CommandFactory, Parser};
use clap_complete::CompleteEnv;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(not(windows))]
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(not(test))]
const DISABLE_READ_ONLY_FAST_OPEN_ENV: &str = "BR_DISABLE_READ_ONLY_FAST_OPEN";

fn main() {
    CompleteEnv::with_factory(Cli::command).complete();

    // Install SIGINT/SIGTERM/SIGHUP handlers before any storage opens so
    // an interrupt during a long-running command unwinds through main
    // and lets `SqliteStorage::Drop` flush the WAL (#270). The handler
    // is process-global and idempotent, so calling it from clap's
    // completion subprocess (above) would also be safe.
    beads_rust::shutdown::install();

    let cli = Cli::parse();
    let json_error_mode = should_render_errors_as_json(&cli);
    let color_error_mode = should_color_human_errors_for_cli(&cli);

    // Initialize logging
    if let Err(e) = init_logging(cli.verbose, cli.quiet, cli.no_color, None) {
        eprintln!("Failed to initialize logging: {e}");
    }
    // Text-mode commands are Unix filters: a reader that closes the pipe
    // early must end the process quietly, not as a SIGABRT core dump (#434).
    if should_restore_default_sigpipe(&cli, json_error_mode) {
        beads_rust::shutdown::restore_default_sigpipe();
    }
    if let Commands::Sync(args) = &cli.command
        && let Err(error) = beads_rust::cli::commands::sync::validate_sync_mode_args(args)
    {
        handle_error(&error, json_error_mode, color_error_mode);
    }

    // Keep storage and every retained authority inside the returning scope.
    // Error exits must run their destructors too: a partial batch can commit
    // writes before returning an error, leaving WAL frames to checkpoint.
    match run(cli, json_error_mode) {
        Ok(exit_code) => beads_rust::shutdown::exit_process(exit_code),
        Err(error) => handle_error(&error, json_error_mode, color_error_mode),
    }
}

#[allow(clippy::too_many_lines)]
fn run(mut cli: Cli, json_error_mode: bool) -> Result<i32> {
    // `BR_READ_ONLY` (#615) refuses before anything is discovered, opened or
    // locked, and implies --no-auto-import --no-auto-flush for the commands
    // it admits: those still read, but nothing at startup may write.
    if read_only_mode_requested() {
        refuse_outside_read_only_mode(&cli.command)?;
        cli.no_auto_import = true;
        cli.no_auto_flush = true;
    }
    // Declare this first so all storage and authority owners unwind before
    // buffered tracing can touch stderr on an error/cancellation return. This
    // includes nested engine and protected-close diagnostics, not just the
    // orchestration events immediately before the read-only handoff.
    let startup_diagnostics = requires_read_only_storage(&cli.command)
        .then(beads_rust::logging::defer_read_startup_diagnostics);
    let output_ctx = OutputContext::from_args(&cli);
    let is_mutating = is_mutating_command(&cli.command);
    let command_supports_auto_import = should_auto_import(&cli.command);
    let mut overrides = build_cli_overrides(&cli);

    // These explicit Git operations work on export blobs. They must also
    // work in a fresh checkout where SQLite has never been initialized.
    if let Commands::Sync(args) = &cli.command
        && (args.check.is_some() || !args.stage.is_empty())
    {
        commands::sync_git_index::execute(args, &overrides, &output_ctx)?;
        return Ok(beads_rust::output::take_output_serialization_failure()
            .map_or(0, |error| error.exit_code()));
    }

    // Validate the captured workspace before startup repair or automatic import
    // can mutate a database under a different workspace's policy/authority.
    if let Commands::Coordination {
        command: beads_rust::cli::CoordinationCommands::Reclaim(args),
    } = &cli.command
        && args.expected_workspace.is_some()
    {
        let beads_dir = config::discover_beads_dir_with_cli(&overrides)?;
        commands::coordination::validate_reclaim_workspace(
            args.expected_workspace.as_deref(),
            &beads_dir,
        )?;
    }

    // Validate `doctor unblock` arguments and (for `--apply`) check the
    // reviewed plan token observationally before Phase 1.5 creates write-lock
    // sidecars in a foreign or stale workspace (#595).
    if let Commands::Doctor(doctor_args) = &cli.command
        && let Some(beads_rust::cli::DoctorSubcommand::Unblock(unblock_args)) =
            &doctor_args.subcommand
    {
        commands::doctor::prevalidate_unblock_apply(doctor_args, unblock_args, &overrides)?;
    }

    // Phase 1: Startup & Discovery (One-time)
    let mut ctx = match StartupContext::init(&overrides) {
        Ok(ctx) => ctx,
        Err(e) => {
            if command_supports_auto_import {
                return Err(e);
            }
            StartupContext::empty(overrides.clone())
        }
    };

    // MCP request handlers use persistent SQLite storage. Reject a resolved
    // JSONL-only mode before even the pending-merge startup gate opens it.
    #[cfg(feature = "mcp")]
    if matches!(cli.command, Commands::Serve(_)) {
        beads_rust::mcp::validate_serve_storage_mode(ctx.no_db())?;
    }

    // The last-touched file records who touched the issue so an id-less
    // mutation never silently acts on another actor's work (GitHub #518).
    if let Some(layer) = ctx.config.as_ref() {
        beads_rust::util::set_process_actor(&config::resolve_actor(layer));
    }

    let mut storage_enabled = ctx.is_initialized() && !ctx.no_db();
    let mut should_auto_import_now =
        command_supports_auto_import && !cli.allow_stale && !ctx.no_auto_import();
    let should_auto_flush_now = is_mutating && !ctx.no_auto_flush();
    let needs_preopened_storage_context = should_auto_import_now || should_auto_flush_now;
    let mut should_preopen_storage =
        should_preopen_storage(storage_enabled, needs_preopened_storage_context);
    // `br serve` runs a long-lived MCP server that opens storage and performs
    // import/flush around each request itself. A preopened storage context
    // would own the database-family authority for the server's whole
    // lifetime, deadlocking the server's own same-process per-request
    // acquisitions and starving other workspace writers, so serve never
    // preopens (its pending-merge startup gate below still runs).
    #[cfg(feature = "mcp")]
    if matches!(cli.command, Commands::Serve(_)) {
        should_auto_import_now = false;
        should_preopen_storage = false;
    }
    let command_needs_write_lock = needs_write_lock(&cli.command);
    let no_db_jsonl_write = ctx.no_db() && no_db_jsonl_write_intent(&cli.command);

    // A committed merge is a durable multi-artifact saga. This pre-lock check
    // is advisory only: it can conservatively disable automatic sync early,
    // but the permitting decision is repeated below under inode-bound
    // database-family authority immediately before any storage open. The merge
    // command itself is the sole mutation allowed to resume that state; doctor
    // owns a richer dedicated finding/refusal surface.
    let pending_merge_disposition = pending_merge_startup_disposition(&cli.command);
    // A valid WAL may outlive its regenerable SHM index, or #507's exact
    // initialized-zero-page poison may leave that index permanently unusable,
    // as does the never-initialized or other-generation index an engine that
    // kept its index in memory leaves behind (br 0.6.0, GH #521).
    // Recover any such derived-cache state under write + sole-opener authority,
    // with a verified private rehearsal and unchanged durable payloads, before
    // classifying the real pending receipt. Read commands never take this
    // repair path. This is an intent boundary, independent of the fast-open
    // optimization and of automatic-sync flags (GH #585).
    let observational_startup = ctx.overrides.read_only_storage
        || matches!(cli.command, Commands::Doctor(_))
        || matches!(&cli.command, Commands::Sync(args) if args.status || (args.reconcile && args.dry_run));
    if storage_enabled
        && !matches!(cli.command, Commands::Doctor(_))
        && !inspects_legacy_database_without_recovery(&cli.command)
        && (command_needs_write_lock
            || should_preopen_storage
            || command_supports_auto_import
            || supports_read_only_fast_open(&cli.command)
            || pending_merge_disposition == PendingMergeStartupDisposition::Refuse)
        && let Some((beads_dir, paths)) = ctx.beads_dir.as_deref().zip(ctx.paths.as_ref())
    {
        // Give ordinary commands the retained run's recovery instruction
        // before schema fallback or automatic repair can obscure it. Actual
        // storage admission repeats this check while retaining its authority.
        refuse_incomplete_database_transition(beads_dir, &paths.db_path)?;
    }
    let mut startup_recovery_lock = if storage_enabled
        && !observational_startup
        && !matches!(cli.command, Commands::Init { .. })
        && (command_needs_write_lock
            || should_preopen_storage
            || pending_merge_disposition == PendingMergeStartupDisposition::Refuse)
        && let Some((beads_dir, paths)) = ctx.beads_dir.as_deref().zip(ctx.paths.as_ref())
        && (commands::doctor_subsystems::schema_migration::torn_wal_present(&paths.db_path)?
            || commands::doctor_subsystems::schema_migration::wal_index_needs_recovery(
                &paths.db_path,
            )?) {
        let lock_dir = config::workspace_write_lock_dir(beads_dir, &paths.db_path);
        let authority = Arc::new(
            beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                &lock_dir,
                &paths.db_path,
                ctx.startup_write_lock_timeout(&cli.command),
            )?,
        );
        refuse_incomplete_database_transition(beads_dir, &paths.db_path)?;
        // A WAL shorter than its header holds no frames; set it aside before
        // any index recovery or engine open so it can never wedge startup.
        if let Some(quarantine) =
            commands::doctor_subsystems::schema_migration::quarantine_torn_wal_for_startup(
                beads_dir,
                &paths.db_path,
                &authority,
            )?
        {
            emit_torn_wal_quarantine_warning(&quarantine, json_error_mode);
        }
        commands::doctor_subsystems::schema_migration::recover_wal_index_for_startup(
            beads_dir,
            &paths.db_path,
            &authority,
        )?;
        Some(authority)
    } else {
        None
    };
    // Only a mutating command may request a reviewed, lossless migration.
    // A refused or missing migration is never permission to reconstruct an
    // existing database from JSONL: events, configuration, and other records
    // may exist only in SQLite. Ordinary reads preserve the original family
    // and use a clearly labelled JSONL view when that command supports it.
    // Diagnostics with generic legacy-schema readers inspect the original.
    if storage_enabled
        && !matches!(cli.command, Commands::Doctor(_) | Commands::Init { .. })
        && !inspects_legacy_database_without_recovery(&cli.command)
        && (command_needs_write_lock
            || should_preopen_storage
            || command_supports_auto_import
            || supports_read_only_fast_open(&cli.command))
        && let Some((beads_dir, paths)) = ctx.beads_dir.clone().zip(ctx.paths.clone())
        && let Ok(Some(found)) =
            stale_schema_version_for_startup(&beads_dir, &paths.db_path, observational_startup)
    {
        let refusal = if observational_startup {
            // Read intent, not fast-open eligibility, protects this boundary.
            Some(stale_schema_observational_refusal(found))
        } else {
            let authority = if let Some(authority) = startup_recovery_lock.as_ref() {
                Arc::clone(authority)
            } else {
                let lock_dir = config::workspace_write_lock_dir(&beads_dir, &paths.db_path);
                Arc::new(
                    beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                        &lock_dir,
                        &paths.db_path,
                        ctx.startup_write_lock_timeout(&cli.command),
                    )?,
                )
            };
            refuse_incomplete_database_transition(&beads_dir, &paths.db_path)?;
            let heal_ctx = commands::doctor_subsystems::schema_heal::HealContext {
                beads_dir: &beads_dir,
                cli: &overrides,
                write_authority: &authority,
            };
            let result = commands::doctor_subsystems::schema_heal::heal_stale_schema(
                &heal_ctx,
                commands::doctor_subsystems::schema_heal::HealMode::Automatic,
            );
            // A fresh authority must be released before the ordinary startup
            // lock below: flock is per open file description, so the same
            // process would block on itself.
            drop(authority);
            match result {
                Ok(commands::doctor_subsystems::schema_heal::HealResult::NotNeeded) => None,
                Ok(commands::doctor_subsystems::schema_heal::HealResult::Healed(outcome)) => {
                    eprintln!("{}", outcome.notice());
                    None
                }
                Ok(commands::doctor_subsystems::schema_heal::HealResult::Refused(audit)) => Some(
                    commands::doctor_subsystems::schema_heal::refusal_error(&audit),
                ),
                // A failed upgrade leaves the old family in place; read-only
                // commands still fall back to the JSONL below.
                Err(error) => Some(error),
            }
        };
        if let Some(refusal) = refusal {
            if !supports_stale_jsonl_fallback(&cli.command) {
                return Err(refusal);
            }
            eprintln!(
                "warning: {refusal}. This read-only command reads issues.jsonl directly instead \
                 (as with --no-db). Database-only records remain in the original database \
                 and may be absent from this view."
            );
            overrides.no_db = Some(true);
            ctx.overrides.no_db = Some(true);
            overrides.read_only_fast_open = false;
            ctx.overrides.read_only_fast_open = false;
            if let Some(layer) = ctx.config.as_mut() {
                layer.merge_from(&overrides.as_layer());
            }
            storage_enabled = false;
            should_auto_import_now = false;
            should_preopen_storage = false;
            startup_recovery_lock = None;
        }
    }
    let mut pending_merge_warning_emitted = false;
    let mut deferred_pending_merge_warning = None;
    let mut deferred_pending_merge_inspection_error = None;
    let pending_merge_advisory_required = ctx.is_initialized()
        && !ctx.no_db()
        && (command_needs_write_lock || should_preopen_storage)
        && pending_merge_disposition == PendingMergeStartupDisposition::ReadOnlyNoAutoSync
        && !matches!(cli.command, Commands::Doctor(_))
        && !inspects_legacy_database_without_recovery(&cli.command);
    // Strict observational startup cannot recover, migrate, or import into
    // the live family during its storage open. Inspect its retained private
    // snapshot below, before freshness, instead of opening another family.
    // Mutations and other startup lanes retain the pre-open authority gates.
    // Commands with their own freshness/storage lifecycle (Sync, Orphans)
    // must keep the original advisory path and command-local admission.
    let inspect_pending_merge_in_preopened_read = pending_merge_advisory_required
        && ctx.overrides.read_only_storage
        && supports_read_only_fast_open(&cli.command)
        && command_supports_auto_import;
    if inspect_pending_merge_in_preopened_read {
        // Explicit no-auto-sync reads used to discard the advisory connection
        // and open storage again in the command. Retain that required read
        // even when no freshness/import/flush work needs a startup context.
        should_preopen_storage = true;
    }
    if pending_merge_advisory_required
        && !inspect_pending_merge_in_preopened_read
        && let Some(paths) = ctx.paths.as_ref()
    {
        match inspect_pending_sync_merge_for_startup(&paths.beads_dir, &paths.db_path) {
            Ok(Some(state)) => {
                emit_pending_sync_merge_warning(&state, json_error_mode);
                pending_merge_warning_emitted = true;
                // Read-only commands remain available, but their convenience
                // auto-import and every command-local storage fallback must
                // not advance either side of the saga. Force current-schema
                // read-only storage even when the user did not pass the
                // normal explicit stale/flush opt-outs.
                should_auto_import_now = false;
                force_pending_merge_read_only_mode(&mut overrides, &mut ctx);
                should_preopen_storage =
                    storage_enabled && supports_read_only_fast_open(&cli.command);
            }
            Ok(None) => {}
            Err(error) => {
                emit_pending_sync_merge_inspection_warning(&error, json_error_mode);
                should_auto_import_now = false;
                force_pending_merge_read_only_mode(&mut overrides, &mut ctx);
                should_preopen_storage =
                    storage_enabled && supports_read_only_fast_open(&cli.command);
            }
        }
    }

    // Phase 1.5: Acquire exclusive write lock before any DB-family open that
    // may apply schema, recover, quarantine sidecars, or write metadata.
    //
    // Issue #243 established the cross-process authority boundary: serialize
    // all mutating operations through a blocking flock on
    // `.beads/.write.lock`. Strict observational opens never enter writable
    // recovery or automatic import. A read that finds changed JSONL requires
    // explicit synchronization; its freshness probe never grants write
    // authority. Mutation startup retains the existing automatic-import lane.
    let ordinary_database_authority_required = should_acquire_startup_write_lock(
        command_needs_write_lock,
        should_preopen_storage,
        ctx.overrides.read_only_fast_open || ctx.overrides.read_only_storage,
    );
    let pending_merge_mutation_gate_required =
        pending_merge_disposition == PendingMergeStartupDisposition::Refuse;
    let startup_database_authority_required = startup_database_authority_required(
        ctx.no_db(),
        ordinary_database_authority_required,
        no_db_jsonl_write,
        pending_merge_mutation_gate_required,
    );
    let write_lock = if let Some(authority) = startup_recovery_lock {
        Some(authority)
    } else if startup_database_authority_required && ctx.is_initialized() {
        let lock_timeout = ctx.startup_write_lock_timeout(&cli.command);
        match ctx
            .beads_dir
            .as_deref()
            .zip(ctx.paths.as_ref())
            .map(|(beads_dir, paths)| {
                let lock_dir = config::workspace_write_lock_dir(beads_dir, &paths.db_path);
                beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                    &lock_dir,
                    &paths.db_path,
                    lock_timeout,
                )
                .map(Arc::new)
            }) {
            Some(Ok(lock)) => Some(lock),
            Some(Err(e)) => {
                // Round-3 fresh-eyes (`beads_rust-sexc`): when the
                // contended command is `br doctor --repair`, surface the
                // structured `ConcurrencyLost` (exit code 5) documented
                // in `doctor_subsystems::exit_codes` instead of the
                // generic lock-acquisition error. Other commands
                // still flow through `handle_error` unchanged.
                if let Commands::Doctor(doctor_args) = &cli.command {
                    let lock_dir = ctx
                        .beads_dir
                        .as_deref()
                        .zip(ctx.paths.as_ref())
                        .map(|(d, paths)| config::workspace_write_lock_dir(d, &paths.db_path))
                        .or_else(|| ctx.beads_dir.clone());
                    let lock_path = lock_dir
                        .as_ref()
                        .map(|d| d.join(".write.lock"))
                        .unwrap_or_else(|| PathBuf::from(".beads/.write.lock"));
                    let lock_display = lock_path.display().to_string();
                    if (doctor_args.repair || doctor_args.repair_indexes)
                        && !doctor_args.robot_triage
                    {
                        let command_name = if doctor_args.repair_indexes {
                            "--repair-indexes"
                        } else {
                            "--repair"
                        };
                        if json_error_mode {
                            let payload = serde_json::json!({
                                "ok": false,
                                "exit_code": beads_rust::cli::commands::doctor_subsystems::exit_codes::DoctorExitCode::ConcurrencyLost.as_i32(),
                                "code": beads_rust::cli::commands::doctor_subsystems::exit_codes::DoctorExitCode::ConcurrencyLost.as_str(),
                                "message": format!(
                                    "Refusing {command_name}: workspace write lock at {lock_display} is held by another process",
                                ),
                                "detail": e.to_string(),
                                "lock_path": lock_display,
                            });
                            // #336: structured JSON errors go to STDOUT in json
                            // mode so robot callers get one clean parseable stream.
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&payload)
                                    .unwrap_or_else(|_| payload.to_string())
                            );
                        } else {
                            eprintln!(
                                "Refusing {command_name}: workspace write lock at {lock_display} is held by another process. \
                                 Wait for the other br invocation to finish or pass --lock-timeout to wait longer. \
                                 Underlying error: {e}",
                            );
                        }
                        return Ok(beads_rust::cli::commands::doctor_subsystems::exit_codes::DoctorExitCode::ConcurrencyLost.as_i32());
                    }
                    if doctor_args.subcommand.is_none() {
                        if is_unwritable_write_lock_open_error(&lock_path, &e) {
                            return Ok(emit_read_only_doctor_write_lock_diagnostic(
                                lock_dir.as_deref(),
                                &e,
                                json_error_mode,
                                doctor_args.robot_triage,
                            ));
                        }
                        if is_write_lock_contention_error(&lock_path, &e) {
                            return Ok(emit_read_only_doctor_live_write_lock_diagnostic(
                                lock_dir.as_deref(),
                                &e,
                                json_error_mode,
                                doctor_args.robot_triage,
                            ));
                        }
                    }
                }
                return Err(e);
            }
            None => None,
        }
    } else {
        None
    };
    if !matches!(cli.command, Commands::Doctor(_))
        && write_lock.is_some()
        && let Some((beads_dir, paths)) = ctx.beads_dir.as_deref().zip(ctx.paths.as_ref())
    {
        // Check before the pending-merge probe binds the namespace or any
        // command can open a writable intermediate database generation.
        refuse_incomplete_database_transition(beads_dir, &paths.db_path)?;
    }
    // Every non-merge DB-family caller inspects only after startup has obtained
    // its database-family write lock. This prevents a concurrent merge from
    // changing the receipt between the gate decision and storage open. Read
    // commands may continue on a classified pending receipt, but only in
    // current-schema read-only mode with automatic sync disabled. Inspection
    // uncertainty fails closed because a fast-open fallback could otherwise
    // recover or migrate the database before the command executes.
    if ctx.is_initialized()
        && ctx.no_db()
        && (no_db_jsonl_write || pending_merge_mutation_gate_required)
        && !matches!(cli.command, Commands::Doctor(_))
        && let Some(paths) = ctx.paths.as_ref()
    {
        let authority = write_lock.as_ref().ok_or_else(|| BeadsError::SyncConflict {
            message:
                "Refusing no-DB mutation because no database-family authority is available for the pending sync-merge gate"
                    .to_string(),
        })?;
        match inspect_pending_sync_merge_for_startup_under_authority(&paths.db_path, authority) {
            Ok(Some(state)) => return Err(pending_sync_merge_no_db_refusal_error(&state)),
            Ok(None) => {}
            Err(error @ BeadsError::SchemaMismatch { .. }) => {
                return Err(reviewed_schema_migration_required(error));
            }
            // An environment refusal (a filesystem that cannot hold the
            // engine's sidecar permission bits, #491) is not inspection
            // uncertainty: surface it as itself, remedy included.
            Err(error @ BeadsError::Config(_)) => {
                return Err(error);
            }
            Err(error) => {
                return Err(BeadsError::SyncConflict {
                    message: format!(
                        "Refusing no-DB mutation because pending sync-merge state could not be inspected under database-family authority: {}",
                        pending_merge_inspection_failure(&error)
                    ),
                });
            }
        }
    } else if ctx.is_initialized()
        && !ctx.no_db()
        && (command_needs_write_lock
            || should_preopen_storage
            || pending_merge_mutation_gate_required)
        && pending_merge_disposition != PendingMergeStartupDisposition::Resume
        && !matches!(cli.command, Commands::Doctor(_))
        && !inspects_legacy_database_without_recovery(&cli.command)
        // Observational startup runs without family write authority. Its
        // advisory inspection either ran above or uses the retained strict
        // read-only snapshot below, before freshness. A strict read cannot
        // enter writable recovery; other fast-open misses reacquire authority
        // and this definitive gate before any writable fallback.
        && !(write_lock.is_none()
            && (ctx.overrides.read_only_fast_open || ctx.overrides.read_only_storage))
        && let Some(paths) = ctx.paths.as_ref()
    {
        let authority = write_lock.as_ref().ok_or_else(|| BeadsError::SyncConflict {
            message:
                "Refusing storage open because no database-family authority is available for the live pending sync-merge gate"
                    .to_string(),
        })?;
        match inspect_pending_sync_merge_for_startup_under_authority(&paths.db_path, authority) {
            Ok(Some(state))
                if pending_merge_disposition == PendingMergeStartupDisposition::Refuse =>
            {
                return Err(pending_sync_merge_refusal_error(&state));
            }
            Ok(Some(state)) => {
                if !pending_merge_warning_emitted {
                    deferred_pending_merge_warning = Some(state);
                }
                should_auto_import_now = false;
                force_pending_merge_read_only_mode(&mut overrides, &mut ctx);
                should_preopen_storage =
                    storage_enabled && supports_read_only_fast_open(&cli.command);
            }
            Ok(None) => {}
            Err(error @ BeadsError::SchemaMismatch { .. }) => {
                return Err(reviewed_schema_migration_required(error));
            }
            // See the no-DB gate above: a named environment refusal is not
            // inspection uncertainty (#491).
            Err(error @ BeadsError::Config(_)) => {
                return Err(error);
            }
            Err(error) => {
                return Err(BeadsError::SyncConflict {
                    message: format!(
                        "Refusing storage open because pending sync-merge state could not be inspected under database-family authority: {}",
                        pending_merge_inspection_failure(&error)
                    ),
                });
            }
        }
    }
    if let Some(write_lock) = write_lock.as_ref()
        && let Some(beads_dir) = ctx.beads_dir.as_deref()
    {
        overrides.mark_database_family_lock_held(beads_dir, write_lock);
    }

    // `br serve` only acquires startup authority for the pending-merge
    // mutation gate above. The server outlives startup, its bootstrap and
    // MCP mutation handlers take the same `.write.lock` flock through fresh
    // descriptors (a same-process conflict, not reentrant), and holding the
    // authority for the server's lifetime would also starve every other
    // workspace writer. The gate verdict is final here, so release both the
    // guard and the marked `Arc` clone before dispatch.
    #[cfg(feature = "mcp")]
    let write_lock = if matches!(cli.command, Commands::Serve(_)) {
        overrides.clear_database_family_lock_marker();
        ctx.overrides.clear_database_family_lock_marker();
        // Shadowing alone would keep the old binding — and its flock — alive
        // until `main` returns; move it out and release it now.
        drop(write_lock);
        None
    } else {
        write_lock
    };

    // Phase 2: Open Storage (One-time)
    let mut storage_result = if should_preopen_storage {
        match open_storage_from_ctx(&mut ctx, write_lock.as_ref()) {
            Ok(res) => Some(res),
            Err(e) => {
                if inspect_pending_merge_in_preopened_read && let Some(paths) = ctx.paths.as_ref() {
                    // A routed read can succeed without local storage. On
                    // this exceptional path, retain the original advisory
                    // verdict and preopen-error policy: missing storage is
                    // distinct from unknown receipt state. Never turn an
                    // inspection error into permission to auto-sync.
                    match inspect_pending_sync_merge_for_startup(&paths.beads_dir, &paths.db_path) {
                        Ok(Some(state)) => {
                            deferred_pending_merge_warning = Some(state);
                            should_auto_import_now = false;
                            force_pending_merge_read_only_mode(&mut overrides, &mut ctx);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            deferred_pending_merge_inspection_error = Some(error);
                            should_auto_import_now = false;
                            force_pending_merge_read_only_mode(&mut overrides, &mut ctx);
                        }
                    }
                }
                if should_auto_import_now {
                    return Err(e);
                }
                None
            }
        }
    } else {
        None
    };

    if inspect_pending_merge_in_preopened_read && let Some(read_storage) = storage_result.as_ref() {
        tracing::debug!(
            target: "br::startup",
            "Pending sync-merge inspection reuses read-only startup storage"
        );
        match commands::doctor::inspect_pending_sync_merge_in_storage(&read_storage.storage) {
            Ok(Some(state)) => {
                deferred_pending_merge_warning = Some(state);
                should_auto_import_now = false;
                force_pending_merge_read_only_mode(&mut overrides, &mut ctx);
            }
            Ok(None) => {}
            Err(error) => {
                deferred_pending_merge_inspection_error = Some(error);
                should_auto_import_now = false;
                force_pending_merge_read_only_mode(&mut overrides, &mut ctx);
            }
        }
    }

    // Phase 3: Freshness and Auto-Import. Mutating startup can refresh witnesses
    // and import. Read-only startup checks content freshness without changing
    // metadata, including legacy receipts retained by a lossless migration.
    // A changed source or a failed probe cannot promote a read to a writer.
    if let Some(paths) = ctx.paths.as_ref()
        && should_auto_import_now
        && storage_result.is_some()
    {
        let allow_external_jsonl = config::implicit_external_jsonl_allowed(
            &paths.beads_dir,
            &paths.db_path,
            &paths.jsonl_path,
        );
        let mut auto_import_write_lock = storage_result
            .as_ref()
            .and_then(config::OpenStorageResult::retained_database_write_authority);
        if !(ctx.overrides.read_only_fast_open || ctx.overrides.read_only_storage)
            && write_lock.is_none()
            && auto_import_write_lock.is_none()
        {
            let lock_timeout = ctx.write_lock_timeout();
            auto_import_write_lock = match ctx.beads_dir.as_deref().map(|beads_dir| {
                let lock_dir = config::workspace_write_lock_dir(beads_dir, &paths.db_path);
                beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                    &lock_dir,
                    &paths.db_path,
                    lock_timeout,
                )
                .map(Arc::new)
            }) {
                Some(Ok(lock)) => Some(lock),
                Some(Err(e)) => return Err(e),
                None => None,
            };
        }
        let import_probe = match storage_result.as_mut() {
            Some(res) if ctx.overrides.read_only_fast_open || ctx.overrides.read_only_storage => {
                auto_import_probe(
                    &res.storage,
                    &paths.beads_dir,
                    &paths.jsonl_path,
                    allow_external_jsonl,
                )
            }
            Some(res) => auto_import_probe_refreshing_witnesses(
                &mut res.storage,
                &paths.beads_dir,
                &paths.jsonl_path,
                allow_external_jsonl,
            ),
            None => Ok(false),
        };
        // A writer publishes issues.jsonl before it commits the hash that
        // matches it. A strict read that lands between the two waits for the
        // writer and observes the family once more instead of refusing; it
        // still never imports, refreshes witnesses, or creates a file.
        let import_probe = if ctx.overrides.read_only_storage
            && write_lock.is_none()
            && matches!(import_probe, Ok(true))
        {
            match reprobe_read_after_in_flight_writer(
                &mut storage_result,
                paths,
                &ctx.overrides,
                allow_external_jsonl,
                inspect_pending_merge_in_preopened_read,
                ctx.write_lock_timeout(),
            ) {
                Ok(ReadAfterWriterReprobe::Stale) => Ok(true),
                Ok(ReadAfterWriterReprobe::Current) => Ok(false),
                Ok(ReadAfterWriterReprobe::Pending(pending)) => {
                    match pending {
                        Ok(state) => deferred_pending_merge_warning = Some(state),
                        Err(error) => deferred_pending_merge_inspection_error = Some(error),
                    }
                    force_pending_merge_read_only_overrides(&mut overrides);
                    force_pending_merge_read_only_overrides(&mut ctx.overrides);
                    Ok(false)
                }
                Err(BeadsError::ShuttingDown) => {
                    let Some(exit_code) = beads_rust::shutdown::exit_code() else {
                        return Err(BeadsError::ShuttingDown);
                    };
                    return Ok(exit_code);
                }
                Err(error) => return Err(error),
            }
        } else {
            import_probe
        };
        let mut should_attempt_auto_import = resolve_auto_import_probe(
            import_probe,
            ctx.overrides.read_only_storage,
            &paths.beads_dir,
        )?;

        if should_attempt_auto_import {
            if (ctx.overrides.read_only_fast_open || ctx.overrides.read_only_storage)
                && write_lock.is_none()
                && auto_import_write_lock.is_none()
            {
                let lock_timeout = ctx.write_lock_timeout();
                tracing::debug!(
                    target: "br::startup",
                    database = %paths.db_path.display(),
                    "Read startup is acquiring write authority for automatic import"
                );
                let acquire_authority = if requires_read_only_storage(&cli.command) {
                    beads_rust::sync::blocking_database_family_write_lock_for_read_startup_with_timeout
                } else {
                    beads_rust::sync::blocking_database_family_write_lock_with_timeout
                };
                auto_import_write_lock = match ctx.beads_dir.as_deref().map(|beads_dir| {
                    let lock_dir = config::workspace_write_lock_dir(beads_dir, &paths.db_path);
                    acquire_authority(&lock_dir, &paths.db_path, lock_timeout).map(Arc::new)
                }) {
                    Some(Ok(lock)) => Some(lock),
                    Some(Err(BeadsError::ShuttingDown)) => {
                        let Some(exit_code) = beads_rust::shutdown::exit_code() else {
                            return Err(BeadsError::ShuttingDown);
                        };
                        // The canceled acquisition has already released every
                        // partial lock and its queue registration before logging.
                        tracing::debug!(
                            target: "br::startup",
                            exit_code,
                            "Read interrupted before automatic import; skipping query execution"
                        );
                        return Ok(exit_code);
                    }
                    Some(Err(e)) => return Err(e),
                    None => None,
                };
            }

            // The first read-only probe is deliberately advisory: JSONL, the
            // pending-merge receipt, or even the canonical database inode can
            // change before we join the writer queue. Reopen the canonical
            // database under the acquired family authority, then reclassify
            // both freshness and pending state on that protected handle. A
            // classified pending receipt keeps the command read-only; probe
            // uncertainty is an error because serving the database anyway
            // could return stale state.
            if requires_read_only_storage(&cli.command)
                && let Some(exit_code) = beads_rust::shutdown::exit_code()
            {
                return Ok(exit_code);
            }
            if (ctx.overrides.read_only_fast_open || ctx.overrides.read_only_storage)
                && let Some(authority) = auto_import_write_lock.as_ref().or(write_lock.as_ref())
            {
                let reprobe = reopen_and_reprobe_fast_open_auto_import_under_authority(
                    &mut storage_result,
                    paths,
                    &ctx.overrides,
                    authority,
                    allow_external_jsonl,
                )?;
                tracing::debug!(
                    target: "br::startup",
                    outcome = match &reprobe {
                        FastOpenAutoImportReprobe::Current => "current",
                        FastOpenAutoImportReprobe::ImportRequired => "import_required",
                        FastOpenAutoImportReprobe::Pending(_) => "pending_merge",
                    },
                    "Protected automatic-import probe complete"
                );
                should_attempt_auto_import = apply_fast_open_auto_import_reprobe(
                    reprobe,
                    pending_merge_warning_emitted,
                    &mut deferred_pending_merge_warning,
                    &mut overrides,
                    &mut ctx.overrides,
                );
            }
        }

        if should_attempt_auto_import {
            let _ = auto_import_write_lock.as_ref();
            let sync_lock = match ctx.beads_dir.as_deref().map(|beads_dir| {
                let lock_dir = config::workspace_write_lock_dir(beads_dir, &paths.db_path);
                beads_rust::sync::try_sync_lock(&lock_dir)
            }) {
                Some(Ok(Some(lock))) => Some(lock),
                Some(Ok(None)) => {
                    tracing::debug!(
                        target: "br::startup",
                        "Auto-import skipped because .sync.lock is held"
                    );
                    None
                }
                Some(Err(e)) => return Err(e),
                None => None,
            };
            if sync_lock.is_some()
                && let Some(res) = storage_result.as_mut()
            {
                if ctx.overrides.read_only_fast_open || ctx.overrides.read_only_storage {
                    let authority = auto_import_write_lock
                        .as_ref()
                        .or(write_lock.as_ref())
                        .ok_or_else(|| BeadsError::SyncConflict {
                            message: "Writable fast-open reopen has no database-family authority"
                                .to_string(),
                        })?;
                    // A positive probe grants import authority only. Wait for
                    // sync admission before opening writable storage: a skipped
                    // import must retain its already verified private snapshot.
                    // This exact-current reopen still forbids schema migration,
                    // database creation, or reconstruction from JSONL (GH #585).
                    if requires_read_only_storage(&cli.command)
                        && let Some(exit_code) = beads_rust::shutdown::exit_code()
                    {
                        return Ok(exit_code);
                    }
                    res.reopen_current_for_auto_import(authority)?;
                }
                let expected_prefix =
                    Some(resolve_auto_import_expected_prefix(res, &ctx.overrides)?);
                // Opening the current database may take time. Recheck after
                // it and prefix resolution, before starting a new import.
                // Storage retains authority through protected close on return;
                // an import already entered still completes before cancellation.
                if requires_read_only_storage(&cli.command)
                    && let Some(exit_code) = beads_rust::shutdown::exit_code()
                {
                    return Ok(exit_code);
                }
                auto_import_if_stale(
                    &mut res.storage,
                    &paths.beads_dir,
                    &paths.jsonl_path,
                    expected_prefix.as_deref(),
                    paths.metadata.deletions_retention_days,
                    allow_external_jsonl,
                    false,
                    false,
                )?;
            }
            // sync_lock drops here, releasing the advisory lock before command execution
        }
    }

    // Honor interruption after any import transaction completes. A canceled
    // read needs no new snapshot. Close storage under its retained authority,
    // then release every orchestration owner before logging the cancellation:
    // a full stderr pipe must not postpone that cleanup indefinitely.
    if requires_read_only_storage(&cli.command)
        && let Some(exit_code) = beads_rust::shutdown::exit_code()
    {
        overrides.clear_database_family_lock_marker();
        ctx.overrides.clear_database_family_lock_marker();
        drop(storage_result);
        drop(write_lock);
        tracing::debug!(
            target: "br::startup",
            exit_code,
            "Read interrupted after startup; skipping query execution"
        );
        return Ok(exit_code);
    }

    // Phase 3.5: A read command's import authority ends with startup, not
    // with its potentially unbounded query or output (GH #586). The storage
    // transition captures a coherent private snapshot and closes the live
    // writable connection while authority still protects its teardown. If
    // that transition cannot be proved safe, return the error and unwind;
    // never continue the read while retaining exclusive workspace access.
    //
    // Every Arc owner matters: the context, its storage, both CLI override
    // sets, and this outer guard can each keep the same flock alive. Release
    // the orchestration owners first; storage retains authority until its
    // verified capture and writable teardown finish. Private snapshot recovery
    // and validation can then proceed without blocking the original's writers.
    // Move the guard explicitly: shadowing alone extends the old binding.
    let write_lock =
        if requires_read_only_storage(&cli.command) || deferred_pending_merge_warning.is_some() {
            overrides.clear_database_family_lock_marker();
            ctx.overrides.clear_database_family_lock_marker();
            drop(write_lock);
            if let Some(res) = storage_result.take() {
                storage_result = Some(res.finish_read_only_startup()?);
            }
            tracing::debug!(
                target: "br::startup",
                "Read startup complete; query execution has no retained writer authority"
            );
            // A signal can also arrive while capturing the snapshot or closing
            // the writable handle. Do not start the query or block on output
            // before honoring it; this return still runs context destructors.
            if let Some(exit_code) = beads_rust::shutdown::exit_code() {
                tracing::debug!(
                    target: "br::startup",
                    exit_code,
                    "Read interrupted after startup; skipping query execution"
                );
                return Ok(exit_code);
            }
            None
        } else {
            write_lock
        };
    if let Some(diagnostics) = startup_diagnostics {
        // Output backpressure may delay this reader, but every startup write
        // authority owner has now been released and other writers can proceed.
        diagnostics.finish();
    }
    if let Some(state) = deferred_pending_merge_warning {
        // stderr can block indefinitely on its consumer. The pending verdict
        // has already disabled every mutation; publish its warning only after
        // all startup authority has ended, including the context's Arc owners.
        emit_pending_sync_merge_warning(&state, json_error_mode);
    }
    if let Some(error) = deferred_pending_merge_inspection_error {
        emit_pending_sync_merge_inspection_warning(&error, json_error_mode);
    }
    // The diagnostic flush or pending warning may itself have waited on a
    // stopped consumer after handoff. Honor signals received during that wait
    // before starting the query; all database authority is already released.
    if requires_read_only_storage(&cli.command)
        && let Some(exit_code) = beads_rust::shutdown::exit_code()
    {
        tracing::debug!(
            target: "br::startup",
            exit_code,
            "Read interrupted after startup; skipping query execution"
        );
        return Ok(exit_code);
    }

    // Phase 4: Command Execution
    let mut deferred_update_output = None;
    let result = match cli.command {
        Commands::Init {
            prefix,
            force,
            backend: _,
        } => commands::init::execute_with_authority(
            prefix,
            force,
            None,
            &output_ctx,
            write_lock.as_ref(),
            cli.lock_timeout,
        ),
        Commands::Create(args) => {
            execute_create_command(&args, &overrides, &output_ctx, &mut storage_result)
        }
        Commands::Update(args) => commands::update::execute_with_deferred_output(
            &args,
            &overrides,
            &output_ctx,
            &mut storage_result,
        )
        .map(|output| deferred_update_output = Some(output)),
        Commands::Delete(args) => {
            commands::delete::execute(&args, cli.json, &overrides, &output_ctx)
        }
        Commands::List(args) => {
            if let Some(res) = storage_result.as_ref() {
                commands::list::execute_with_storage(&args, &overrides, &output_ctx, res)
            } else {
                commands::list::execute(&args, cli.json, &overrides, &output_ctx)
            }
        }
        Commands::Comments(args) => {
            if let (Some(res), Some(beads_dir)) = (storage_result.as_ref(), ctx.beads_dir.as_ref())
            {
                match commands::comments::execute_with_storage_ctx(
                    &args,
                    cli.json,
                    &overrides,
                    &output_ctx,
                    beads_dir,
                    res,
                ) {
                    Ok(true) => Ok(()),
                    Ok(false) => {
                        commands::comments::execute(&args, cli.json, &overrides, &output_ctx)
                    }
                    Err(err) => Err(err),
                }
            } else {
                commands::comments::execute(&args, cli.json, &overrides, &output_ctx)
            }
        }
        Commands::Search(args) => {
            if let Some(res) = storage_result.as_ref() {
                commands::search::execute_with_storage_ctx(&args, &overrides, &output_ctx, res)
            } else {
                commands::search::execute(&args, cli.json, &overrides, &output_ctx)
            }
        }
        Commands::Show(args) => {
            if let (Some(res), Some(beads_dir)) = (storage_result.as_ref(), ctx.beads_dir.as_ref())
            {
                commands::show::execute_with_storage_ctx(
                    &args,
                    &overrides,
                    &output_ctx,
                    beads_dir,
                    res,
                )
            } else {
                commands::show::execute(&args, cli.json, &overrides, &output_ctx)
            }
        }
        Commands::Close(args) => commands::close::execute_cli_with_storage(
            &args,
            cli.json || args.robot,
            &overrides,
            &output_ctx,
            &mut storage_result,
        ),
        Commands::Reopen(args) => {
            commands::reopen::execute(&args, cli.json || args.robot, &overrides, &output_ctx)
        }
        Commands::Q(args) => commands::q::execute(args, &overrides, &output_ctx),
        Commands::Dep { command } => {
            if let (Some(res), Some(beads_dir)) = (storage_result.as_ref(), ctx.beads_dir.as_ref())
            {
                match commands::dep::execute_with_storage_ctx(
                    &command,
                    cli.json,
                    &overrides,
                    &output_ctx,
                    beads_dir,
                    res,
                ) {
                    Ok(true) => Ok(()),
                    Ok(false) => {
                        commands::dep::execute(&command, cli.json, &overrides, &output_ctx)
                    }
                    Err(err) => Err(err),
                }
            } else {
                commands::dep::execute(&command, cli.json, &overrides, &output_ctx)
            }
        }
        Commands::Epic { command } => {
            if let Some(res) = storage_result.as_ref() {
                match commands::epic::execute_with_storage_ctx(
                    &command,
                    &overrides,
                    &output_ctx,
                    res,
                ) {
                    Ok(true) => Ok(()),
                    Ok(false) => {
                        commands::epic::execute(&command, cli.json, &overrides, &output_ctx)
                    }
                    Err(err) => Err(err),
                }
            } else {
                commands::epic::execute(&command, cli.json, &overrides, &output_ctx)
            }
        }
        Commands::Gate { command } => commands::gate::execute(&command, &overrides, &output_ctx),
        Commands::Capacity { command } => {
            commands::capacity::execute(&command, &overrides, &output_ctx)
        }
        Commands::Label { command } => {
            if let Some(res) = storage_result.as_ref() {
                match commands::label::execute_with_storage(
                    &command,
                    cli.json,
                    &output_ctx,
                    &res.storage,
                ) {
                    Ok(true) => Ok(()),
                    Ok(false) => {
                        commands::label::execute(&command, cli.json, &overrides, &output_ctx)
                    }
                    Err(err) => Err(err),
                }
            } else {
                commands::label::execute(&command, cli.json, &overrides, &output_ctx)
            }
        }
        Commands::Coordination { command } => match command {
            beads_rust::cli::CoordinationCommands::Status(args) => {
                if let (Some(res), Some(beads_dir)) =
                    (storage_result.as_ref(), ctx.beads_dir.as_ref())
                {
                    commands::coordination::execute_status_with_storage_ctx(
                        &args,
                        &overrides,
                        &output_ctx,
                        beads_dir,
                        res,
                    )
                } else {
                    commands::coordination::execute_status(&args, &overrides, &output_ctx)
                }
            }
            beads_rust::cli::CoordinationCommands::Reclaim(args) => {
                commands::coordination::execute_reclaim_with_storage(
                    &args,
                    &overrides,
                    &output_ctx,
                    &mut storage_result,
                )
            }
        },
        Commands::Count(args) => {
            if let Some(res) = storage_result.as_ref() {
                commands::count::execute_with_storage(&args, &output_ctx, &res.storage)
            } else {
                commands::count::execute(&args, cli.json, &overrides, &output_ctx)
            }
        }
        Commands::Capabilities(args) => commands::capabilities::execute(&args, &output_ctx),
        Commands::Stale(args) => storage_result.as_ref().map_or_else(
            || commands::stale::execute(&args, &overrides, &output_ctx),
            |res| commands::stale::execute_with_storage(&args, &output_ctx, &res.storage),
        ),
        Commands::Lint(args) => {
            if let Some(res) = storage_result.as_ref() {
                match commands::lint::execute_with_storage_ctx(&args, &output_ctx, res) {
                    Ok(true) => Ok(()),
                    Ok(false) => commands::lint::execute(&args, cli.json, &overrides, &output_ctx),
                    Err(err) => Err(err),
                }
            } else {
                commands::lint::execute(&args, cli.json, &overrides, &output_ctx)
            }
        }
        Commands::Ready(args) => {
            if let (Some(res), Some(beads_dir)) = (storage_result.as_ref(), ctx.beads_dir.as_ref())
            {
                commands::ready::execute_with_storage_ctx(
                    &args,
                    &overrides,
                    &output_ctx,
                    beads_dir,
                    res,
                )
            } else {
                commands::ready::execute(&args, cli.json, &overrides, &output_ctx)
            }
        }
        Commands::RobotDocs { command } => commands::robot_docs::execute(&command, &output_ctx),
        Commands::Scheduler(args) => {
            if let (Some(res), Some(beads_dir)) = (storage_result.as_ref(), ctx.beads_dir.as_ref())
            {
                commands::scheduler::execute_with_storage_ctx(
                    &args,
                    &overrides,
                    &output_ctx,
                    beads_dir,
                    res,
                )
            } else {
                commands::scheduler::execute(&args, cli.json, &overrides, &output_ctx)
            }
        }
        Commands::Blocked(args) => {
            if let (Some(res), Some(beads_dir)) = (storage_result.as_ref(), ctx.beads_dir.as_ref())
            {
                commands::blocked::execute_with_storage_ctx(
                    &args,
                    &overrides,
                    &output_ctx,
                    beads_dir,
                    res,
                )
            } else {
                commands::blocked::execute(&args, cli.json || args.robot, &overrides, &output_ctx)
            }
        }
        Commands::Sync(args) => commands::sync::execute(
            &args,
            cli.json,
            &overrides,
            &output_ctx,
            write_lock.is_some(),
        ),
        Commands::VcsStatus(args) => commands::vcs::execute(&args, &overrides, &output_ctx),
        Commands::Doctor(args) => commands::doctor::execute(&args, &overrides, &output_ctx),
        Commands::Info(args) => commands::info::execute(&args, &overrides, &output_ctx),
        Commands::Schema(args) => commands::schema::execute(&args, &overrides, &output_ctx),
        Commands::Where => commands::r#where::execute(&overrides, &output_ctx),
        Commands::Version(args) => commands::version::execute(&args, &output_ctx),

        #[cfg(feature = "mcp")]
        Commands::Serve(args) => beads_rust::mcp::run_serve(&args, &overrides),

        #[cfg(feature = "self_update")]
        Commands::Upgrade(args) => commands::upgrade::execute(&args, &output_ctx),
        Commands::Completions(args) => commands::completions::execute(&args, &output_ctx),
        Commands::Audit { command } => {
            commands::audit::execute(&command, cli.json, &overrides, &output_ctx)
        }
        Commands::Stats(args) | Commands::Status(args) => {
            if let (Some(res), Some(beads_dir)) = (storage_result.as_ref(), ctx.beads_dir.as_ref())
            {
                commands::stats::execute_with_storage_ctx(
                    &args,
                    &overrides,
                    &output_ctx,
                    beads_dir,
                    res,
                )
            } else {
                commands::stats::execute(&args, cli.json || args.robot, &overrides, &output_ctx)
            }
        }
        Commands::Config { command } => {
            commands::config::execute(&command, cli.json, &overrides, &output_ctx)
        }
        Commands::History(args) => commands::history::execute(args, &overrides, &output_ctx),
        Commands::Defer(args) => {
            commands::defer::execute_defer(&args, cli.json || args.robot, &overrides, &output_ctx)
        }
        Commands::Undefer(args) => {
            commands::defer::execute_undefer(&args, cli.json || args.robot, &overrides, &output_ctx)
        }
        Commands::Orphans(args) if !args.fix => {
            if let (Some(res), Some(beads_dir)) = (storage_result.as_ref(), ctx.beads_dir.as_ref())
            {
                commands::orphans::execute_with_storage_ctx(
                    &args,
                    cli.json || args.robot,
                    &overrides,
                    &output_ctx,
                    beads_dir,
                    res,
                )
            } else {
                commands::orphans::execute(&args, cli.json || args.robot, &overrides, &output_ctx)
            }
        }
        Commands::Orphans(args) => {
            commands::orphans::execute(&args, cli.json || args.robot, &overrides, &output_ctx)
        }
        Commands::Changelog(args) => {
            if let (Some(res), Some(beads_dir)) = (storage_result.as_ref(), ctx.beads_dir.as_ref())
            {
                commands::changelog::execute_with_storage_ctx(
                    &args,
                    cli.json || args.robot,
                    &output_ctx,
                    beads_dir,
                    res,
                )
            } else {
                commands::changelog::execute(&args, cli.json || args.robot, &overrides, &output_ctx)
            }
        }
        Commands::Query { command } => {
            if is_read_only_query_command(&command) {
                if let Some(res) = storage_result.as_mut() {
                    commands::query::execute_with_storage_ctx(
                        &command,
                        &overrides,
                        &output_ctx,
                        res,
                    )
                } else {
                    commands::query::execute(&command, &overrides, &output_ctx)
                }
            } else {
                commands::query::execute(&command, &overrides, &output_ctx)
            }
        }
        Commands::Graph(args) => {
            if let (Some(res), Some(beads_dir)) = (storage_result.as_ref(), ctx.beads_dir.as_ref())
            {
                commands::graph::execute_with_storage_ctx(
                    &args,
                    &overrides,
                    &output_ctx,
                    beads_dir,
                    res,
                )
            } else {
                commands::graph::execute(&args, &overrides, &output_ctx)
            }
        }
        Commands::Agents(args) => {
            let agents_args = commands::agents::AgentsArgs {
                add: args.add,
                remove: args.remove,
                update: args.update,
                check: args.check,
                dry_run: args.dry_run,
                force: args.force,
            };
            commands::agents::execute(&agents_args, &output_ctx)
        }
    };

    result?;

    // Cooperative shutdown: if a SIGINT/SIGTERM/SIGHUP arrived while
    // the command was executing, skip the auto-flush phase and let
    // every local — including `storage_result` — drop on the way out
    // of `run`, so `SqliteStorage::Drop` checkpoints the WAL before
    // the process exits (#270).
    if let Some(exit_code) = beads_rust::shutdown::exit_code() {
        drop(storage_result);
        drop(overrides);
        drop(ctx);
        drop(write_lock);
        if let Some(output) = deferred_update_output {
            output.render(&output_ctx);
        }
        return Ok(exit_code);
    }

    // Phase 5: Auto-Flush (with advisory flock to serialize concurrent access)
    let mut auto_flush_failure = None;
    if is_mutating
        && !ctx.no_auto_flush()
        && let (Some(res), Some(paths)) = (storage_result.as_mut(), ctx.paths.as_ref())
    {
        let sync_lock_dir = config::workspace_write_lock_dir(&paths.beads_dir, &paths.db_path);
        let sync_lock = match beads_rust::sync::try_sync_lock(&sync_lock_dir) {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => {
                let err = BeadsError::Config(format!(
                    "Automatic JSONL export skipped because sync lock at {} is held by another process",
                    sync_lock_dir.join(".sync.lock").display()
                ));
                auto_flush_failure = Some((paths.beads_dir.clone(), paths.jsonl_path.clone(), err));
                None
            }
            Err(e) => {
                auto_flush_failure = Some((paths.beads_dir.clone(), paths.jsonl_path.clone(), e));
                None
            }
        };

        // The history knobs (`sync.history_enabled`, BR_HISTORY_MIN_INTERVAL_SECS)
        // are resolved once here and handed to the exporter; auto-flush must
        // never snapshot with `HistoryConfig::default()` (GitHub #484).
        let history = res.resolved_history_config();
        if let Some(_sync_lock) = sync_lock
            && let Err(e) = res.auto_flush_under_retained_authority(
                &paths.beads_dir,
                &paths.jsonl_path,
                config::implicit_external_jsonl_allowed(
                    &paths.beads_dir,
                    &paths.db_path,
                    &paths.jsonl_path,
                ),
                paths.metadata.deletions_retention_days,
                history,
            )
        {
            auto_flush_failure = Some((paths.beads_dir.clone(), paths.jsonl_path.clone(), e));
        }
    }

    // Close writable storage under its authority before releasing every Arc
    // owner of the family lock (#270). A captured update receipt and any
    // auto-flush warning contain only owned data: output backpressure must not
    // extend this completed mutation's workspace critical section.
    drop(storage_result);
    drop(overrides);
    drop(ctx);
    drop(write_lock);
    if let Some(output) = deferred_update_output {
        output.render(&output_ctx);
    }
    if let Some((beads_dir, jsonl_path, error)) = auto_flush_failure {
        commands::report_auto_flush_failure(&output_ctx, &beads_dir, &jsonl_path, &error);
    }

    if let Some(err) = beads_rust::output::take_output_serialization_failure() {
        return Ok(err.exit_code());
    }

    // A command emitted its normal output and any auto-flush has now completed,
    // but detected a condition that must surface to scripted callers via a
    // non-zero exit code (e.g. `dep cycles` with cycles present, or `create -f`
    // that dropped declared dependency edges) — see #368. Storage and writer
    // authority have already completed their protected teardown above.
    if let Some(exit_code) = beads_rust::output::take_pending_exit_code() {
        return Ok(exit_code);
    }

    // Successful exit goes through the same funnel as every other exit
    // path (#439): on Windows, letting `main` return would reach the CRT
    // `exit()` teardown, where an atexit/TLS destructor joining a thread
    // that `ExitProcess` already terminated aborts with 0xC0000409 and
    // corrupts the exit code of a command that worked. Storage and all writer
    // authority owners have already been released before response rendering.
    Ok(0)
}

struct StartupContext {
    overrides: config::CliOverrides,
    startup: Option<config::StartupConfig>,
    beads_dir: Option<PathBuf>,
    paths: Option<config::ConfigPaths>,
    config: Option<config::ConfigLayer>,
}

impl StartupContext {
    fn init(overrides: &config::CliOverrides) -> Result<Self> {
        let beads_dir = config::discover_beads_dir_with_cli(overrides)?;
        let startup = config::load_startup_config_with_paths(&beads_dir, overrides.db.as_ref())?;

        // Merge startup config with CLI overrides to form the effective bootstrap config
        let mut final_config = startup.merged_config.clone();
        final_config.merge_from(&overrides.as_layer());
        let paths = startup.paths.clone();

        Ok(Self {
            overrides: overrides.clone(),
            startup: Some(startup),
            beads_dir: Some(beads_dir),
            paths: Some(paths),
            config: Some(final_config),
        })
    }

    fn empty(overrides: config::CliOverrides) -> Self {
        Self {
            overrides,
            startup: None,
            beads_dir: None,
            paths: None,
            config: None,
        }
    }

    fn is_initialized(&self) -> bool {
        self.beads_dir.is_some()
    }

    fn no_db(&self) -> bool {
        self.config
            .as_ref()
            .and_then(config::no_db_from_layer)
            .unwrap_or(false)
    }

    fn no_auto_import(&self) -> bool {
        self.config
            .as_ref()
            .and_then(config::no_auto_import_from_layer)
            .unwrap_or(false)
    }

    fn no_auto_flush(&self) -> bool {
        self.config
            .as_ref()
            .and_then(config::no_auto_flush_from_layer)
            .unwrap_or(false)
    }

    fn configured_write_lock_timeout(&self) -> Option<u64> {
        self.config
            .as_ref()
            .and_then(config::lock_timeout_from_layer)
            .or(self.overrides.lock_timeout)
    }

    fn write_lock_timeout(&self) -> Option<u64> {
        self.configured_write_lock_timeout()
            .or(Some(beads_rust::sync::default_write_lock_timeout_ms()))
    }

    fn startup_write_lock_timeout(&self, command: &Commands) -> Option<u64> {
        if command_is_doctor_repair(command) {
            self.configured_write_lock_timeout().or(Some(0))
        } else {
            self.write_lock_timeout()
        }
    }
}

fn command_is_doctor_repair(command: &Commands) -> bool {
    matches!(command, Commands::Doctor(args) if (args.repair || args.repair_indexes) && !args.robot_triage)
}

const fn doctor_subcommand_needs_write_lock(args: &beads_rust::cli::DoctorArgs) -> bool {
    if args.selftest || args.bundle.is_some() {
        return false;
    }
    !doctor_requires_read_only_storage(args)
}

const fn doctor_requires_read_only_storage(args: &beads_rust::cli::DoctorArgs) -> bool {
    match &args.subcommand {
        None => args.robot_triage || args.dry_run || !(args.repair || args.repair_indexes),
        Some(beads_rust::cli::DoctorSubcommand::Undo(undo)) => undo.dry_run,
        Some(beads_rust::cli::DoctorSubcommand::Unblock(unblock)) => !unblock.apply,
        Some(beads_rust::cli::DoctorSubcommand::MigrateSchema(migration)) => {
            match &migration.command {
                beads_rust::cli::DoctorMigrateSchemaCommand::Plan(_) => true,
                beads_rust::cli::DoctorMigrateSchemaCommand::Heal(heal) => heal.dry_run,
                beads_rust::cli::DoctorMigrateSchemaCommand::Undo(undo) => undo.dry_run,
                beads_rust::cli::DoctorMigrateSchemaCommand::Apply(_)
                | beads_rust::cli::DoctorMigrateSchemaCommand::Recover(_) => false,
            }
        }
        Some(
            beads_rust::cli::DoctorSubcommand::Capabilities(_)
            | beads_rust::cli::DoctorSubcommand::RobotDocs(_)
            | beads_rust::cli::DoctorSubcommand::Health(_)
            | beads_rust::cli::DoctorSubcommand::Ls(_)
            | beads_rust::cli::DoctorSubcommand::Explain(_),
        ) => true,
    }
}

fn open_storage_from_ctx(
    ctx: &mut StartupContext,
    write_authority: Option<&Arc<beads_rust::sync::DatabaseFamilyWriteLock>>,
) -> Result<config::OpenStorageResult> {
    let startup = ctx.startup.take().ok_or(BeadsError::NotInitialized)?;
    if let Some(write_authority) = write_authority {
        config::open_storage_with_startup_config_under_write_lock(
            startup,
            &ctx.overrides,
            false,
            write_authority,
        )
    } else {
        config::open_storage_with_startup_config(startup, &ctx.overrides, false)
    }
}

fn resolve_auto_import_expected_prefix(
    storage_result: &config::OpenStorageResult,
    cli: &config::CliOverrides,
) -> Result<String> {
    let layer = storage_result.load_config(cli)?;
    Ok(config::id_config_from_layer(&layer).prefix)
}

/// A freshness finding does not grant write intent. Refuse a read before it can
/// acquire import authority, reopen writable storage, or refresh witnesses.
fn resolve_auto_import_probe(
    probe: Result<bool>,
    read_only_storage: bool,
    beads_dir: &Path,
) -> Result<bool> {
    if read_only_storage {
        if probe? {
            return Err(BeadsError::SyncConflict {
                message: format!(
                    "Read-only command found JSONL changes requiring import in {}. \
                     Run `br sync --import-only` in that workspace, or pass \
                     `--allow-stale` or `--no-auto-import` to inspect the existing database \
                     without changing it",
                    beads_dir.display(),
                ),
            });
        }
        return Ok(false);
    }
    Ok(probe.unwrap_or_else(|error| {
        tracing::debug!(
            target: "br::startup",
            error = %error,
            "Automatic-import probe failed; retrying under database-family authority"
        );
        true
    }))
}

fn execute_create_command(
    args: &beads_rust::cli::CreateArgs,
    overrides: &config::CliOverrides,
    output_ctx: &OutputContext,
    storage_result: &mut Option<config::OpenStorageResult>,
) -> Result<()> {
    commands::create::execute_with_storage(args, overrides, output_ctx, storage_result.take())
}

const fn should_preopen_storage(
    storage_enabled: bool,
    needs_preopened_storage_context: bool,
) -> bool {
    storage_enabled && needs_preopened_storage_context
}

const fn sync_mode_opens_storage(args: &beads_rust::cli::SyncArgs) -> bool {
    args.flush_only || args.import_only || args.merge || args.reconcile || args.status
}

const fn should_acquire_startup_write_lock(
    command_needs_write_lock: bool,
    should_preopen_storage: bool,
    read_only_fast_open: bool,
) -> bool {
    // Read-only fast-open commands try the current-schema read-only engine
    // path before joining the writer-lock queue (1b75961a, reverted by the
    // 251b501b rescue merge and restored here). A fast-open miss clears
    // `read_only_fast_open` and reacquires the family authority inside
    // config before any recovery or writable fallback, and pending-merge
    // mutation gates still force the lock through
    // `startup_database_authority_required`.
    !read_only_fast_open && (command_needs_write_lock || should_preopen_storage)
}

// The startup gate genuinely composes four independent boolean facts; a
// struct would only rename them without adding meaning at the single call
// site.
#[allow(clippy::fn_params_excessive_bools)]
const fn startup_database_authority_required(
    no_db: bool,
    ordinary_database_authority_required: bool,
    no_db_jsonl_write: bool,
    pending_merge_mutation_gate_required: bool,
) -> bool {
    if pending_merge_mutation_gate_required {
        return true;
    }
    if no_db {
        no_db_jsonl_write
    } else {
        ordinary_database_authority_required
    }
}

/// Determine if a command potentially mutates data and triggers auto-flush.
const fn is_mutating_command(cmd: &Commands) -> bool {
    match cmd {
        Commands::Create(args) => !args.dry_run,
        Commands::Delete(args) => !args.dry_run,
        Commands::Update(_)
        | Commands::Close(_)
        | Commands::Reopen(_)
        | Commands::Q(_)
        | Commands::Defer(_)
        | Commands::Undefer(_) => true,
        Commands::Dep { command } => matches!(
            command,
            beads_rust::cli::DepCommands::Add(_)
                | beads_rust::cli::DepCommands::Import(_)
                | beads_rust::cli::DepCommands::Remove(_)
        ),
        Commands::Label { command } => matches!(
            command,
            beads_rust::cli::LabelCommands::Add(_)
                | beads_rust::cli::LabelCommands::Remove(_)
                | beads_rust::cli::LabelCommands::Rename(_)
        ),
        Commands::Comments(args) => matches!(
            args.command.as_ref(),
            Some(
                beads_rust::cli::CommentCommands::Add(_)
                    | beads_rust::cli::CommentCommands::Edit(_)
                    | beads_rust::cli::CommentCommands::Redact(_)
                    | beads_rust::cli::CommentCommands::Delete(_)
            )
        ),
        Commands::Epic { command } => matches!(
            command,
            beads_rust::cli::EpicCommands::CloseEligible(args) if !args.dry_run
        ),
        Commands::Orphans(args) => args.fix,
        Commands::Coordination { command } => {
            matches!(command, beads_rust::cli::CoordinationCommands::Reclaim(_))
        }
        _ => false,
    }
}

/// Read intent must not depend on whether a command has a fast-open
/// optimization. In particular, info, activity-bearing stats, and routed
/// issue reads must never authorize startup repair or a writable fallback.
const fn requires_read_only_storage(cmd: &Commands) -> bool {
    if supports_read_only_fast_open(cmd) {
        return true;
    }
    match cmd {
        Commands::Create(args) => args.dry_run,
        Commands::Delete(args) => args.dry_run,
        Commands::Sync(args) => commands::sync::requires_read_only_storage(args),
        Commands::Doctor(args) => doctor_requires_read_only_storage(args),
        Commands::Info(_) | Commands::Where => true,
        #[cfg(feature = "mcp")]
        Commands::Serve(_) => true,
        Commands::Config { command } => matches!(
            command,
            beads_rust::cli::ConfigCommands::List { .. }
                | beads_rust::cli::ConfigCommands::Get { .. }
                | beads_rust::cli::ConfigCommands::Path
                | beads_rust::cli::ConfigCommands::Schema { .. }
        ),
        Commands::Gate { command } => matches!(command, beads_rust::cli::GateCommands::List(_)),
        Commands::Capacity { command } => !is_mutating_capacity_command(command),
        Commands::Label { command } => matches!(command, beads_rust::cli::LabelCommands::List(_)),
        Commands::Audit { command } => matches!(
            command,
            beads_rust::cli::AuditCommands::Log(_) | beads_rust::cli::AuditCommands::Summary(_)
        ),
        Commands::Epic { command } => matches!(
            command,
            beads_rust::cli::EpicCommands::CloseEligible(args) if args.dry_run
        ),
        _ => false,
    }
}

/// These diagnostics already read generic tables through observational
/// snapshots and do not require the current application schema. Their
/// snapshots verify source identity and contents without writer locks. Never
/// heal or substitute JSONL for the original configuration and row counts.
const fn inspects_legacy_database_without_recovery(cmd: &Commands) -> bool {
    matches!(
        cmd,
        Commands::Info(_)
            | Commands::Where
            | Commands::Config {
                command: beads_rust::cli::ConfigCommands::List { .. }
                    | beads_rust::cli::ConfigCommands::Get { .. }
            }
    )
}

const fn command_is_sync_merge(cmd: &Commands) -> bool {
    matches!(cmd, Commands::Sync(args) if args.merge)
}

/// Return true for every command that can mutate tracker or workspace state
/// while a committed sync merge is awaiting artifact reconciliation.
///
/// This is deliberately broader than [`is_mutating_command`], which only
/// controls the ordinary post-command auto-flush. Explicit sync modes, saved
/// queries, gate reports, doctor recovery, history/config maintenance, and
/// append-only audit commands mutate without using that auto-flush path.
const fn command_must_refuse_during_pending_merge(cmd: &Commands) -> bool {
    if is_mutating_command(cmd) {
        return true;
    }
    match cmd {
        Commands::Init { .. } => true,
        Commands::Sync(args) => {
            args.flush_only
                || args.import_only
                || (args.reconcile && !args.dry_run)
                || (args.reconcile_additive && args.apply)
                || (args.migrate_source_repo_path && args.apply)
        }
        Commands::Doctor(args) => {
            !doctor_requires_read_only_storage(args) && !args.selftest && args.bundle.is_none()
        }
        Commands::Gate { command } => {
            matches!(command, beads_rust::cli::GateCommands::Report(_))
        }
        Commands::Capacity { command } => is_mutating_capacity_command(command),
        Commands::Query { command } => matches!(
            command,
            beads_rust::cli::QueryCommands::Save(_) | beads_rust::cli::QueryCommands::Delete(_)
        ),
        Commands::Config { command } => matches!(
            command,
            beads_rust::cli::ConfigCommands::Set { .. }
                | beads_rust::cli::ConfigCommands::Delete { .. }
                | beads_rust::cli::ConfigCommands::Edit
        ),
        Commands::History(args) => matches!(
            args.command,
            Some(
                beads_rust::cli::HistoryCommands::Restore { .. }
                    | beads_rust::cli::HistoryCommands::Prune { .. }
            )
        ),
        Commands::Audit { command } => matches!(
            command,
            beads_rust::cli::AuditCommands::Record(_)
                | beads_rust::cli::AuditCommands::Coordination(_)
                | beads_rust::cli::AuditCommands::Label(_)
        ),
        Commands::Agents(args) => !args.dry_run && (args.add || args.remove || args.update),
        #[cfg(feature = "mcp")]
        Commands::Serve(_) => true,
        _ => false,
    }
}

/// Keep capacity mutation classification exhaustive so a future subcommand
/// cannot silently bypass the pending-merge refusal gate.
const fn is_mutating_capacity_command(command: &beads_rust::cli::CapacityCommands) -> bool {
    match command {
        beads_rust::cli::CapacityCommands::Exempt(_)
        | beads_rust::cli::CapacityCommands::Renew(_)
        | beads_rust::cli::CapacityCommands::Revoke(_) => true,
        beads_rust::cli::CapacityCommands::Exemptions(_) => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingMergeStartupDisposition {
    /// The dedicated merge command owns receipt validation and saga resume.
    Resume,
    /// A tracker/workspace mutation must fail before storage open.
    Refuse,
    /// A read-only command may run, but automatic import/export is disabled.
    ReadOnlyNoAutoSync,
}

const fn pending_merge_startup_disposition(cmd: &Commands) -> PendingMergeStartupDisposition {
    if command_is_sync_merge(cmd) {
        PendingMergeStartupDisposition::Resume
    } else if command_must_refuse_during_pending_merge(cmd) {
        PendingMergeStartupDisposition::Refuse
    } else {
        PendingMergeStartupDisposition::ReadOnlyNoAutoSync
    }
}

fn force_pending_merge_read_only_mode(
    overrides: &mut config::CliOverrides,
    ctx: &mut StartupContext,
) {
    force_pending_merge_read_only_overrides(overrides);
    force_pending_merge_read_only_overrides(&mut ctx.overrides);
}

fn force_pending_merge_read_only_overrides(overrides: &mut config::CliOverrides) {
    overrides.no_auto_import = Some(true);
    overrides.no_auto_flush = Some(true);
    overrides.read_only_fast_open = true;
    overrides.read_only_storage = true;
}

fn pending_sync_merge_refusal_error(state: &commands::doctor::PendingSyncMergeState) -> BeadsError {
    let phase = state.phase.as_deref().unwrap_or("unknown");
    let receipt = state.receipt_id.as_deref().unwrap_or("unvalidated");
    BeadsError::SyncConflict {
        message: format!(
            "Refusing non-merge mutation while pending sync-merge state is {} (phase={phase}, receipt={receipt}): {}. Run `br sync --merge` to resume and verify artifact reconciliation first",
            state.condition_name(),
            state.diagnostic
        ),
    }
}

fn reviewed_schema_migration_required(source: BeadsError) -> BeadsError {
    source.reviewed_schema_migration_required()
}

/// Refusal for a read command that found a stale schema. A subsequent
/// migration must establish full preservation; JSONL is not a database backup.
fn stale_schema_observational_refusal(found: u32) -> BeadsError {
    BeadsError::WithContext {
        context: format!(
            "the tracker database is on schema {found}; read-only commands never upgrade or \
             rebuild it. Run `br doctor migrate-schema plan --json` to inspect the \
             reviewed lossless migration path before upgrading"
        ),
        source: Box::new(BeadsError::SchemaMismatch {
            expected: beads_rust::storage::schema::CURRENT_SCHEMA_VERSION,
            found: i32::try_from(found).unwrap_or(i32::MAX),
        }),
    }
}

fn stale_schema_version_for_startup(
    beads_dir: &Path,
    db_path: &Path,
    observational: bool,
) -> Result<Option<u32>> {
    if observational {
        with_database_transition_observation(beads_dir, db_path, || {
            config::stale_schema_version_without_mutation(db_path)
        })
    } else {
        let _admission = beads_rust::sync::DatabaseOpenerLease::register(db_path)?;
        refuse_incomplete_database_transition(beads_dir, db_path)?;
        commands::doctor_subsystems::schema_heal::stale_schema_version(db_path)
    }
}

fn pending_sync_merge_no_db_refusal_error(
    state: &commands::doctor::PendingSyncMergeState,
) -> BeadsError {
    BeadsError::SyncConflict {
        message: format!(
            "Refusing no-DB JSONL mutation while pending sync-merge state is {}: {}. The database saga owns this JSONL generation; rerun `br sync --merge` without `--no-db` to reconcile it first",
            state.condition_name(),
            state.diagnostic
        ),
    }
}

fn inspect_pending_sync_merge_for_startup(
    beads_dir: &Path,
    db_path: &Path,
) -> Result<Option<commands::doctor::PendingSyncMergeState>> {
    // A missing database is the normal pre-import state for a JSONL-only
    // checkout and cannot contain a pending merge receipt, so the advisory
    // startup inspection must not push such workspaces into degraded
    // read-only mode (#414, #409 cluster A). Doctor still reports the
    // missing database as a finding through its stricter public inspector.
    with_database_transition_observation(beads_dir, db_path, || {
        match fs::symlink_metadata(db_path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            _ => commands::doctor::inspect_pending_sync_merge_at_path(db_path),
        }
    })
}

fn inspect_pending_sync_merge_for_startup_under_authority(
    db_path: &Path,
    authority: &Arc<beads_rust::sync::DatabaseFamilyWriteLock>,
) -> Result<Option<commands::doctor::PendingSyncMergeState>> {
    // Binding an exactly absent database under the held family authority
    // makes that absence definitive for the startup gate. The subsequent
    // writable open may then initialize/import it without leaving an
    // unchecked replacement window.
    if authority.bind_database_inode_for_mutation()? {
        authority.verify_database_authority()?;
        return Ok(None);
    }
    commands::doctor::inspect_pending_sync_merge_under_authority(db_path, authority)
}

/// What a strict read sees once the writer it overlapped has finished.
#[derive(Debug)]
enum ReadAfterWriterReprobe {
    /// The settled family matches its JSONL: serve the read.
    Current,
    /// No writer authority to wait on, or JSONL is still newer: refuse.
    Stale,
    /// A pending sync-merge receipt, or an error inspecting it, appeared in the
    /// reopened family: serve read-only with the pending warning, as startup does.
    Pending(Result<commands::doctor::PendingSyncMergeState>),
}

/// Wait out an in-flight JSONL publication (a shared hold on the JSONL-family
/// authority, bounded by `lock_timeout`), then reopen the strict read-only
/// storage and probe JSONL freshness once more while still holding it, so no
/// publication can be half done during that look. The hold ends before this
/// returns, before any query runs.
///
/// The read never waits for the database-family authority: a process can own
/// that family without publishing anything, and a read must not queue behind
/// it or hold one authority component while waiting for another (#586). JSONL
/// that is newer than the database with no publication in flight is refused
/// at once, as before the wait existed.
fn reprobe_read_after_in_flight_writer(
    storage_result: &mut Option<config::OpenStorageResult>,
    paths: &config::ConfigPaths,
    overrides: &config::CliOverrides,
    allow_external_jsonl: bool,
    inspect_pending_merge: bool,
    lock_timeout: Option<u64>,
) -> Result<ReadAfterWriterReprobe> {
    let frozen_startup = storage_result
        .as_ref()
        .map(config::OpenStorageResult::retained_startup_config)
        .ok_or_else(|| BeadsError::SyncConflict {
            message: "Read-only storage disappeared before its post-writer reopen".to_string(),
        })?;
    let observed = beads_rust::sync::observe_after_in_flight_jsonl_publication(
        &paths.jsonl_path,
        lock_timeout,
        || {
            tracing::debug!(
                target: "br::startup",
                database = %paths.db_path.display(),
                "Read found JSONL newer than the database; observing it again after any in-flight publication"
            );
            drop(storage_result.take());
            let reopened = storage_result.insert(config::open_storage_with_startup_config(
                frozen_startup.clone(),
                overrides,
                false,
            )?);
            if inspect_pending_merge {
                match commands::doctor::inspect_pending_sync_merge_in_storage(&reopened.storage) {
                    Ok(None) => {}
                    Ok(Some(state)) => return Ok(ReadAfterWriterReprobe::Pending(Ok(state))),
                    Err(error) => return Ok(ReadAfterWriterReprobe::Pending(Err(error))),
                }
            }
            let stale = auto_import_probe(
                &reopened.storage,
                &paths.beads_dir,
                &paths.jsonl_path,
                allow_external_jsonl,
            )?;
            Ok(if stale {
                ReadAfterWriterReprobe::Stale
            } else {
                ReadAfterWriterReprobe::Current
            })
        },
    )?;
    Ok(observed.unwrap_or(ReadAfterWriterReprobe::Stale))
}

#[derive(Debug)]
enum FastOpenAutoImportReprobe {
    Current,
    ImportRequired,
    Pending(commands::doctor::PendingSyncMergeState),
}

fn reopen_and_reprobe_fast_open_auto_import_under_authority(
    storage_result: &mut Option<config::OpenStorageResult>,
    paths: &config::ConfigPaths,
    overrides: &config::CliOverrides,
    authority: &Arc<beads_rust::sync::DatabaseFamilyWriteLock>,
    allow_external_jsonl: bool,
) -> Result<FastOpenAutoImportReprobe> {
    let mut canonical_overrides = overrides.clone();
    canonical_overrides.read_only_fast_open = true;
    canonical_overrides.read_only_storage = true;
    canonical_overrides.mark_database_family_lock_held(&paths.beads_dir, authority);

    // The pre-lock read-only connection may refer to an inode that a writer
    // replaced while this process waited for authority. Never make a
    // post-lock freshness decision through that orphaned handle. Retain the
    // original startup snapshot so config drift cannot mix DB and JSONL
    // routing generations during the protected reopen.
    let frozen_startup = storage_result
        .as_ref()
        .map(config::OpenStorageResult::retained_startup_config)
        .ok_or_else(|| BeadsError::SyncConflict {
            message: "Canonical fast-open storage disappeared before its protected reopen"
                .to_string(),
        })?;
    drop(storage_result.take());
    let reopened = config::open_storage_with_startup_config_under_write_lock(
        frozen_startup,
        &canonical_overrides,
        false,
        authority,
    )?;
    *storage_result = Some(reopened);

    if let Some(state) =
        inspect_pending_sync_merge_for_startup_under_authority(&paths.db_path, authority)?
    {
        return Ok(FastOpenAutoImportReprobe::Pending(state));
    }

    let Some(storage_result) = storage_result.as_ref() else {
        return Err(BeadsError::SyncConflict {
            message: "Canonical fast-open storage disappeared before the protected freshness probe"
                .to_string(),
        });
    };
    if auto_import_probe(
        &storage_result.storage,
        &paths.beads_dir,
        &paths.jsonl_path,
        allow_external_jsonl,
    )? {
        Ok(FastOpenAutoImportReprobe::ImportRequired)
    } else {
        Ok(FastOpenAutoImportReprobe::Current)
    }
}

fn apply_fast_open_auto_import_reprobe(
    reprobe: FastOpenAutoImportReprobe,
    pending_merge_warning_emitted: bool,
    deferred_pending_merge_warning: &mut Option<commands::doctor::PendingSyncMergeState>,
    overrides: &mut config::CliOverrides,
    startup_overrides: &mut config::CliOverrides,
) -> bool {
    match reprobe {
        FastOpenAutoImportReprobe::ImportRequired => true,
        FastOpenAutoImportReprobe::Current => false,
        FastOpenAutoImportReprobe::Pending(state) => {
            if !pending_merge_warning_emitted {
                *deferred_pending_merge_warning = Some(state);
            }
            force_pending_merge_read_only_overrides(overrides);
            force_pending_merge_read_only_overrides(startup_overrides);
            false
        }
    }
}

fn emit_torn_wal_quarantine_warning(
    quarantine: &commands::doctor_subsystems::schema_migration::TornWalQuarantine,
    json_mode: bool,
) {
    let message = format!(
        "Moved a torn {}-byte WAL sidecar (shorter than its 32-byte header, so it held no \
         committed frames) out of the database family; the database file is intact",
        quarantine.wal_length
    );
    let retained: Vec<String> = quarantine
        .quarantined_paths
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    if json_mode {
        let payload = serde_json::json!({
            "level": "warning",
            "code": "torn_wal_quarantined",
            "message": message,
            "retained_paths": retained,
        });
        eprintln!(
            "{}",
            serde_json::to_string(&payload).unwrap_or_else(|_| payload.to_string())
        );
    } else {
        eprintln!(
            "warning: {message}. Original bytes retained at: {}",
            retained.join(", ")
        );
    }
}

fn emit_pending_sync_merge_warning(
    state: &commands::doctor::PendingSyncMergeState,
    json_mode: bool,
) {
    if json_mode {
        let payload = serde_json::json!({
            "level": "warning",
            "code": "sync_merge_pending",
            "message": "Read-only command is proceeding with auto-import and auto-flush disabled because a sync merge is pending",
            "pending_sync_merge": state,
            "remediation": "Run `br sync --merge` before any tracker mutation."
        });
        eprintln!(
            "{}",
            serde_json::to_string(&payload).unwrap_or_else(|_| payload.to_string())
        );
    } else {
        eprintln!(
            "warning: pending sync merge is {} (phase={}, receipt={}): {}. \
             Read-only command will proceed with automatic sync disabled; run `br sync --merge` before mutating.",
            state.condition_name(),
            state.phase.as_deref().unwrap_or("unknown"),
            state.receipt_id.as_deref().unwrap_or("unvalidated"),
            state.diagnostic
        );
    }
}

/// The inspection failure behind a pending-merge refusal or warning. When the
/// engine refused on the WAL index (`BusyRecovery`), name the one command
/// that rebuilds every index shape: ordinary commands fail on the same
/// refusal, so "restore read access" alone leaves the operator stuck.
fn pending_merge_inspection_failure(error: &BeadsError) -> String {
    if error.is_busy_recovery() {
        format!(
            "{error}. {}",
            beads_rust::error::WAL_INDEX_RECOVERY_REMEDIATION
        )
    } else {
        error.to_string()
    }
}

fn emit_pending_sync_merge_inspection_warning(error: &BeadsError, json_mode: bool) {
    if json_mode {
        let remediation = if error.is_busy_recovery() {
            beads_rust::error::WAL_INDEX_RECOVERY_REMEDIATION
        } else {
            "Run `br doctor --json` and restore read-only database-family access before mutating."
        };
        let payload = serde_json::json!({
            "level": "warning",
            "code": "sync_merge_pending_unknown",
            "message": "Read-only command is proceeding with automatic sync disabled because pending merge state could not be inspected",
            "inspection_error": error.to_string(),
            "remediation": remediation
        });
        eprintln!(
            "{}",
            serde_json::to_string(&payload).unwrap_or_else(|_| payload.to_string())
        );
    } else {
        eprintln!(
            "warning: could not prove that no sync merge is pending ({error}). \
             Read-only command will proceed with automatic sync disabled; do not mutate until `br doctor` succeeds."
        );
    }
}

/// Determine whether a no-DB command can rewrite the resolved JSONL family.
///
/// This is intentionally separate from [`is_mutating_command`]: explicit sync
/// modes suppress the normal post-command auto-flush, but `--flush-only` and
/// `--merge` still publish JSONL themselves. They must therefore acquire the
/// JSONL-family authority before loading their in-memory snapshot, not only
/// inside the eventual exporter after an ABA window has already opened.
const fn no_db_jsonl_write_intent(cmd: &Commands) -> bool {
    if is_mutating_command(cmd) {
        return true;
    }
    matches!(
        cmd,
        Commands::Sync(args) if args.flush_only || args.merge
    )
}

/// Determine if a command must hold `.write.lock` for its whole execution.
const fn needs_write_lock(cmd: &Commands) -> bool {
    if is_mutating_command(cmd) {
        return true;
    }
    match cmd {
        // Every command in this arm can open or snapshot the SQLite DB family.
        // Serialize them before command execution so `--allow-stale`,
        // `--no-auto-import`, and direct command-local open paths do not bypass
        // the startup lock that protects recovery/schema/default metadata work.
        //
        // Every explicit DB-backed sync mode must open storage inside
        // `sync::execute`.
        // `--flush-only` looks like a "just rewrite JSONL" path but also calls
        // `finalize_export` inside a `with_write_transaction`, updating dirty
        // flags, export hashes, and metadata (jsonl_content_hash,
        // last_export_time, needs_flush). Without the `.write.lock`, a
        // concurrent `br sync --flush-only` racing with another process's
        // auto-flush (or a second `--flush-only`) can trip fsqlite's
        // concurrent-write deadlock that this lock was specifically added
        // to prevent (issue #243). `--status` only renders status after open,
        // but opening storage can still apply schema/runtime defaults or
        // recover the DB family, so it must also serialize before open.
        // `br sync --witness` hashes JSONL and returns before opening SQLite, so
        // it also should not block behind DB writers. Bare `br sync` is invalid
        // and fails validation before storage open, so it should not block on
        // `.write.lock` just to report an argument error.
        // Doctor inspects a live SQLite DB family via snapshot copy + rollback
        // write probe, so it must serialize with writers — merged into this arm
        // (identical body as Sync/Init) to satisfy clippy::match_same_arms.
        Commands::List(_)
        | Commands::Show(_)
        | Commands::Search(_)
        | Commands::Coordination { .. }
        | Commands::Ready(_)
        | Commands::Scheduler(_)
        | Commands::Blocked(_)
        | Commands::Count(_)
        | Commands::Stale(_)
        | Commands::Lint(_)
        | Commands::Stats(_)
        | Commands::Status(_)
        | Commands::Changelog(_)
        | Commands::Graph(_)
        | Commands::Comments(_)
        | Commands::Dep { .. }
        | Commands::Label { .. }
        | Commands::Epic { .. }
        | Commands::Query { .. }
        | Commands::Orphans(_)
        | Commands::Audit { .. }
        | Commands::Info(_)
        | Commands::Where
        | Commands::Init { .. } => true,
        Commands::Doctor(args) => doctor_subcommand_needs_write_lock(args),
        Commands::Sync(args) => sync_mode_opens_storage(args),
        Commands::Config { command } => !matches!(
            command,
            beads_rust::cli::ConfigCommands::Path
                | beads_rust::cli::ConfigCommands::Edit
                | beads_rust::cli::ConfigCommands::Schema { .. }
        ),
        Commands::History(args) => matches!(
            args.command,
            Some(
                beads_rust::cli::HistoryCommands::Restore { .. }
                    | beads_rust::cli::HistoryCommands::Prune { .. }
            )
        ),
        _ => false,
    }
}

const fn should_auto_import(cmd: &Commands) -> bool {
    match cmd {
        Commands::Create(args) => !args.dry_run,
        Commands::Delete(args) => !args.dry_run,
        Commands::Epic {
            command: beads_rust::cli::EpicCommands::CloseEligible(args),
        } => !args.dry_run,
        Commands::List(_)
        | Commands::Show(_)
        | Commands::Search(_)
        | Commands::Coordination { .. }
        | Commands::Ready(_)
        | Commands::Scheduler(_)
        | Commands::Blocked(_)
        | Commands::Count(_)
        | Commands::Stale(_)
        | Commands::Lint(_)
        | Commands::Stats(_)
        | Commands::Status(_)
        | Commands::Changelog(_)
        | Commands::Graph(_)
        | Commands::Update(_)
        | Commands::Close(_)
        | Commands::Reopen(_)
        | Commands::Q(_)
        | Commands::Defer(_)
        | Commands::Undefer(_)
        | Commands::Comments(_)
        | Commands::Dep { .. }
        | Commands::Label { .. }
        | Commands::Epic { .. }
        | Commands::Gate { .. }
        | Commands::Capacity { .. }
        | Commands::Query { .. } => true,

        Commands::Init { .. }
        | Commands::Sync(_)
        | Commands::Doctor(_)
        | Commands::Info(_)
        | Commands::Capabilities(_)
        | Commands::RobotDocs { .. }
        | Commands::Schema(_)
        | Commands::Where
        | Commands::Version(_)
        | Commands::VcsStatus(_)
        | Commands::Completions(_)
        | Commands::Audit { .. }
        | Commands::Orphans(_)
        | Commands::Config { .. }
        | Commands::History(_)
        | Commands::Agents(_) => false,

        #[cfg(feature = "mcp")]
        Commands::Serve(_) => false,

        #[cfg(feature = "self_update")]
        Commands::Upgrade(_) => false,
    }
}

const fn supports_read_only_fast_open(cmd: &Commands) -> bool {
    match cmd {
        // `--reconcile --dry-run` is read-only by contract: it plans without
        // opening a write transaction, so it may share the status fast path.
        Commands::Sync(args) => args.status || (args.reconcile && args.dry_run),
        Commands::Stats(_)
        | Commands::Status(_)
        | Commands::Coordination {
            command: beads_rust::cli::CoordinationCommands::Status(_),
        }
        | Commands::List(_)
        | Commands::Show(_)
        | Commands::Search(_)
        | Commands::Ready(_)
        | Commands::Scheduler(_)
        | Commands::Blocked(_)
        | Commands::Count(_)
        | Commands::Stale(_)
        | Commands::Lint(_)
        | Commands::Changelog(_)
        | Commands::Graph(_)
        | Commands::Orphans(beads_rust::cli::OrphansArgs { fix: false, .. })
        | Commands::Comments(beads_rust::cli::CommentsArgs {
            command: None | Some(beads_rust::cli::CommentCommands::List(_)),
            ..
        })
        | Commands::Epic {
            command: beads_rust::cli::EpicCommands::Status(_),
        } => true,
        Commands::Dep { command } => is_read_only_dep_command(command),
        Commands::Label { command } => is_read_only_label_listing(command),
        Commands::Query { command } => is_read_only_query_command(command),
        _ => false,
    }
}

/// A private JSONL view can answer issue projections, but it cannot stand in
/// for database-only saved queries, dirty markers, or reconciliation state.
/// Those commands must inspect the original current schema or refuse.
const fn supports_stale_jsonl_fallback(cmd: &Commands) -> bool {
    supports_read_only_fast_open(cmd) && !matches!(cmd, Commands::Query { .. } | Commands::Sync(_))
}

/// Commands whose default freshness contract can use a nonmutating JSONL
/// probe on a current-schema read-only connection, reopening writable storage
/// only after a positive probe has been repeated under database-family
/// authority. This is intentionally narrower than all read-only fast-open
/// commands: activity-bearing stats/status and issue-specific lint retain the
/// ordinary startup path.
const fn supports_auto_import_read_only_probe(cmd: &Commands) -> bool {
    match cmd {
        // Sync never participates in startup auto-import. Both status and the
        // reconcile planner are observational, so their default invocations
        // can use the same current-schema lock-free open without requiring
        // redundant explicit auto-sync opt-outs.
        Commands::Sync(args) => args.status || (args.reconcile && args.dry_run),
        Commands::List(_)
        | Commands::Show(_)
        | Commands::Search(_)
        | Commands::Coordination {
            command: beads_rust::cli::CoordinationCommands::Status(_),
        }
        | Commands::Ready(_)
        | Commands::Scheduler(_)
        | Commands::Blocked(_)
        | Commands::Count(_)
        | Commands::Stale(_)
        | Commands::Changelog(_)
        | Commands::Graph(_)
        | Commands::Comments(beads_rust::cli::CommentsArgs {
            command: None | Some(beads_rust::cli::CommentCommands::List(_)),
            ..
        })
        | Commands::Epic {
            command: beads_rust::cli::EpicCommands::Status(_),
        } => true,
        Commands::Lint(args) => args.ids.is_empty(),
        Commands::Label { command } => is_read_only_label_listing(command),
        Commands::Dep { command } => is_read_only_dep_command(command),
        Commands::Query { command } => is_read_only_query_command(command),
        Commands::Stats(args) | Commands::Status(args) => args.no_activity,
        _ => false,
    }
}

const fn is_read_only_dep_command(command: &beads_rust::cli::DepCommands) -> bool {
    match command {
        beads_rust::cli::DepCommands::List(_)
        | beads_rust::cli::DepCommands::Tree(_)
        | beads_rust::cli::DepCommands::Cycles(_) => true,
        beads_rust::cli::DepCommands::Add(_)
        | beads_rust::cli::DepCommands::Import(_)
        | beads_rust::cli::DepCommands::Remove(_) => false,
    }
}

const fn is_read_only_label_listing(command: &beads_rust::cli::LabelCommands) -> bool {
    match command {
        beads_rust::cli::LabelCommands::ListAll
        | beads_rust::cli::LabelCommands::List(beads_rust::cli::LabelListArgs { issue: None }) => {
            true
        }
        beads_rust::cli::LabelCommands::Add(_)
        | beads_rust::cli::LabelCommands::Remove(_)
        | beads_rust::cli::LabelCommands::List(_)
        | beads_rust::cli::LabelCommands::Rename(_) => false,
    }
}

const fn is_read_only_query_command(command: &beads_rust::cli::QueryCommands) -> bool {
    match command {
        beads_rust::cli::QueryCommands::Run(_) | beads_rust::cli::QueryCommands::List => true,
        beads_rust::cli::QueryCommands::Save(_) | beads_rust::cli::QueryCommands::Delete(_) => {
            false
        }
    }
}

fn command_requested_output_format(cmd: &Commands) -> Option<OutputFormat> {
    match cmd {
        Commands::List(args) => args.format,
        Commands::Search(args) => args.filters.format,
        Commands::Show(args) => args.format.map(Into::into),
        Commands::Coordination { command } => match command {
            beads_rust::cli::CoordinationCommands::Status(args) => args.format.map(Into::into),
            beads_rust::cli::CoordinationCommands::Reclaim(_) => None,
        },
        Commands::Capabilities(args) => args.format.map(Into::into),
        Commands::RobotDocs { command } => match command {
            beads_rust::cli::RobotDocsCommands::Guide(args) => args.format.map(Into::into),
        },
        Commands::Ready(args) => args.format.map(Into::into),
        Commands::Scheduler(args) => args.format.map(Into::into),
        Commands::Blocked(args) => args.format.map(Into::into),
        Commands::Stats(args) | Commands::Status(args) => args.format.map(Into::into),
        Commands::Schema(args) => args.format.map(Into::into),
        Commands::Dep { command } => match command {
            beads_rust::cli::DepCommands::List(args) => args.format.map(Into::into),
            beads_rust::cli::DepCommands::Tree(_)
            | beads_rust::cli::DepCommands::Add(_)
            | beads_rust::cli::DepCommands::Import(_)
            | beads_rust::cli::DepCommands::Remove(_)
            | beads_rust::cli::DepCommands::Cycles(_) => None,
        },
        Commands::Query { command } => match command {
            beads_rust::cli::QueryCommands::Run(args) => args.filters.format,
            beads_rust::cli::QueryCommands::Save(_)
            | beads_rust::cli::QueryCommands::List
            | beads_rust::cli::QueryCommands::Delete(_) => None,
        },
        _ => None,
    }
}

fn should_render_errors_as_json_with_env(
    cli: &Cli,
    env_output_format: Option<OutputFormat>,
) -> bool {
    cli.json
        || command_requests_robot_json(&cli.command)
        || matches!(
            command_requested_output_format(&cli.command).or(env_output_format),
            Some(OutputFormat::Json | OutputFormat::Toon)
        )
}

fn should_render_errors_as_json(cli: &Cli) -> bool {
    should_render_errors_as_json_with_env(cli, OutputFormat::from_env())
}

/// Whether this invocation should let a closed stdout pipe terminate the
/// process the way every other Unix filter does (`br list | head`), instead
/// of panicking inside `println!` and aborting with SIGABRT under
/// `panic = "abort"` (#434).
///
/// `structured_output` is the same verdict that routes errors to JSON: when
/// it is set, output streams through the JSON/TOON writers, which already
/// classify a broken pipe as a non-error and exit 0, so that contract is
/// preserved. `br serve` keeps `EPIPE` as an error so its stdio transport can
/// shut the server down cooperatively. Everything else prints through bare
/// `println!` sites that cannot classify `EPIPE`, so the kernel's default
/// `SIGPIPE` action is the only disposition that ends them cleanly.
const fn should_restore_default_sigpipe(cli: &Cli, structured_output: bool) -> bool {
    if structured_output {
        return false;
    }
    #[cfg(feature = "mcp")]
    if matches!(cli.command, Commands::Serve(_)) {
        return false;
    }
    #[cfg(not(feature = "mcp"))]
    let _ = cli;
    true
}

const fn should_color_human_errors(
    no_color_flag: bool,
    plain_environment: bool,
    stderr_is_terminal: bool,
) -> bool {
    !no_color_flag && !plain_environment && stderr_is_terminal
}

fn should_color_human_errors_for_cli(cli: &Cli) -> bool {
    should_color_human_errors(
        cli.no_color,
        std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
            || std::env::var("TERM").as_deref() == Ok("dumb"),
        io::stderr().is_terminal(),
    )
}

/// Handle errors with structured output support.
fn handle_error(err: &BeadsError, json_mode: bool, color_mode: bool) -> ! {
    let structured = StructuredError::from_error(err);
    // A shutdown error exits with the first signal's conventional status
    // (143 for SIGTERM), the same status a command that finishes after the
    // signal returns.
    let exit_code = if matches!(err, BeadsError::ShuttingDown) {
        beads_rust::shutdown::exit_code().unwrap_or_else(|| structured.code.exit_code())
    } else {
        structured.code.exit_code()
    };

    if json_mode {
        // #336: In `--json` mode, route the structured JSON error envelope to
        // STDOUT (where success JSON already goes) so robot callers read ONE
        // clean, parseable stream. tracing/log lines stay on stderr (see
        // `logging::init_logging`, which writes to `std::io::stderr`), so the
        // stdout JSON is never interleaved with diagnostic noise.
        let json = structured.to_json();
        println!(
            "{}",
            serde_json::to_string_pretty(&json).unwrap_or_else(|_| json.to_string())
        );
    } else {
        // Human mode: errors stay on stderr so stdout remains usable for the
        // command's normal (non-error) output and pipelines.
        eprintln!("{}", structured.to_human(color_mode));
    }

    beads_rust::shutdown::exit_process(exit_code);
}

fn emit_read_only_doctor_write_lock_diagnostic(
    beads_dir: Option<&Path>,
    err: &BeadsError,
    json_mode: bool,
    robot_triage: bool,
) -> i32 {
    let lock_path = beads_dir
        .map(|dir| dir.join(".write.lock"))
        .unwrap_or_else(|| PathBuf::from(".beads/.write.lock"));
    let lock_display = lock_path.display().to_string();
    let remediation = format!("`chmod u+w {lock_display}` (preserve the existing lock file)");
    let message = format!(
        "{lock_display} is not writable by owner; br doctor cannot acquire the startup workspace lock for live inspection"
    );
    let exit_code =
        beads_rust::cli::commands::doctor_subsystems::exit_codes::DoctorExitCode::FindingsPresent;

    if json_mode {
        let payload = if robot_triage {
            read_only_doctor_write_lock_triage_payload(
                &lock_path,
                &message,
                &remediation,
                &err.to_string(),
            )
        } else {
            read_only_doctor_write_lock_payload(
                &lock_path,
                &message,
                &remediation,
                &err.to_string(),
            )
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
        );
    } else {
        eprintln!(
            "br doctor found an issue before live inspection could start:\n\
             permissions.write_lock: warn\n\
             {message}\n\
             Remediation: {remediation}\n\
             Underlying error: {err}",
        );
    }

    exit_code.as_i32()
}

fn is_unwritable_write_lock_open_error(lock_path: &Path, err: &BeadsError) -> bool {
    let BeadsError::Config(message) = err else {
        return false;
    };
    (message.contains("Failed to open write lock")
        || message.contains("Failed to open workspace write lock"))
        && write_lock_lacks_owner_write(lock_path)
}

fn is_write_lock_contention_error(lock_path: &Path, err: &BeadsError) -> bool {
    matches!(
        err,
        BeadsError::WriteLockTimeout { role, path_display, .. }
            if role == "workspace write lock"
                && path_display == &lock_path.display().to_string()
    )
}

fn emit_read_only_doctor_live_write_lock_diagnostic(
    beads_dir: Option<&Path>,
    err: &BeadsError,
    json_mode: bool,
    robot_triage: bool,
) -> i32 {
    let lock_path = beads_dir
        .map(|dir| dir.join(".write.lock"))
        .unwrap_or_else(|| PathBuf::from(".beads/.write.lock"));
    let lock_display = lock_path.display().to_string();
    let message = format!(
        "Workspace advisory lock at {lock_display} is owned by another process; doctor did not inspect live state"
    );
    let exit_code =
        beads_rust::cli::commands::doctor_subsystems::exit_codes::DoctorExitCode::ConcurrencyLost;

    if json_mode {
        let payload = if robot_triage {
            read_only_doctor_live_write_lock_triage_payload(&lock_path, &message, &err.to_string())
        } else {
            read_only_doctor_live_write_lock_payload(&lock_path, &message, &err.to_string())
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
        );
    } else {
        eprintln!(
            "br doctor could not begin live inspection:\n\
             write_lock: warn\n\
             {message}\n\
             Wait for the owning process to finish and retry. Do not move or delete the lock inode.\n\
             Underlying error: {err}",
        );
    }

    exit_code.as_i32()
}

fn read_only_doctor_live_write_lock_triage_payload(
    lock_path: &Path,
    message: &str,
    startup_error: &str,
) -> serde_json::Value {
    read_only_doctor_startup_triage_payload(
        lock_path,
        message,
        startup_error,
        "fm-concurrency_primitives-orphaned-write-lock",
        "P1",
        "live_owner",
        None,
        beads_rust::cli::commands::doctor_subsystems::exit_codes::DoctorExitCode::ConcurrencyLost,
    )
}

fn read_only_doctor_write_lock_triage_payload(
    lock_path: &Path,
    message: &str,
    remediation: &str,
    startup_error: &str,
) -> serde_json::Value {
    read_only_doctor_startup_triage_payload(
        lock_path,
        message,
        startup_error,
        "fm-state_files-orphaned-write-lock",
        "P2",
        "owner_not_writable",
        Some(remediation),
        beads_rust::cli::commands::doctor_subsystems::exit_codes::DoctorExitCode::FindingsPresent,
    )
}

#[allow(clippy::too_many_arguments)]
fn read_only_doctor_startup_triage_payload(
    lock_path: &Path,
    message: &str,
    startup_error: &str,
    finding_id: &str,
    severity: &str,
    reason: &str,
    remediation: Option<&str>,
    exit_code: beads_rust::cli::commands::doctor_subsystems::exit_codes::DoctorExitCode,
) -> serde_json::Value {
    use beads_rust::cli::commands::doctor_subsystems::surface::{
        TriageFinding, build_triage_envelope,
    };

    let envelope = build_triage_envelope(
        0,
        1,
        0,
        vec![TriageFinding {
            id: finding_id.to_string(),
            severity: severity.to_string(),
            message: message.to_string(),
        }],
    );
    let mut payload = serde_json::to_value(envelope).unwrap_or_else(|serialization_error| {
        serde_json::json!({
            "schema_version": "br.doctor.triage.v1",
            "summary": "doctor could not begin live inspection",
            "findings": [{
                "id": finding_id,
                "severity": severity,
                "message": message,
            }],
            "actions_planned": [],
            "recommended_command": "br doctor",
            "capabilities_url": "br doctor capabilities --format json",
            "robot_docs_command": "br doctor robot-docs",
            "quick_ref": {"healthy": 0, "warn": 1, "error": 0},
            "serialization_error": serialization_error.to_string(),
        })
    });
    if let Some(object) = payload.as_object_mut() {
        object.insert("ok".to_string(), serde_json::Value::Bool(false));
        object.insert(
            "exit_code".to_string(),
            serde_json::Value::from(exit_code.as_i32()),
        );
        object.insert(
            "code".to_string(),
            serde_json::Value::String(exit_code.as_str().to_string()),
        );
        object.insert(
            "inspection_state".to_string(),
            serde_json::Value::String("not_started".to_string()),
        );
        object.insert(
            "lock_path".to_string(),
            serde_json::Value::String(lock_path.display().to_string()),
        );
        object.insert(
            "reason".to_string(),
            serde_json::Value::String(reason.to_string()),
        );
        object.insert(
            "startup_error".to_string(),
            serde_json::Value::String(startup_error.to_string()),
        );
        if let Some(remediation) = remediation {
            object.insert(
                "remediation".to_string(),
                serde_json::Value::String(remediation.to_string()),
            );
        }
    }
    payload
}

fn read_only_doctor_live_write_lock_payload(
    lock_path: &Path,
    message: &str,
    startup_error: &str,
) -> serde_json::Value {
    let exit_code =
        beads_rust::cli::commands::doctor_subsystems::exit_codes::DoctorExitCode::ConcurrencyLost;
    serde_json::json!({
        "ok": false,
        "exit_code": exit_code.as_i32(),
        "code": exit_code.as_str(),
        "inspection_state": "not_started",
        "checks": [{
            "name": "write_lock",
            "status": "warn",
            "message": message,
            "details": {
                "path": lock_path.display().to_string(),
                "reason": "live_owner",
                "startup_error": startup_error,
                "finding_id": "fm-concurrency_primitives-orphaned-write-lock",
                "remediation": "Wait for the owning process to finish and retry; do not move or delete the lock inode.",
            },
        }],
    })
}

#[cfg(unix)]
fn write_lock_lacks_owner_write(lock_path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    let Ok(meta) = fs::symlink_metadata(lock_path) else {
        return false;
    };
    meta.is_file() && !meta.file_type().is_symlink() && (meta.permissions().mode() & 0o200) == 0
}

#[cfg(not(unix))]
fn write_lock_lacks_owner_write(_lock_path: &Path) -> bool {
    false
}

fn read_only_doctor_write_lock_payload(
    lock_path: &Path,
    message: &str,
    remediation: &str,
    startup_error: &str,
) -> serde_json::Value {
    let mut details = serde_json::json!({
        "path": lock_path.display().to_string(),
        "remediation": remediation,
        "startup_error": startup_error,
        "finding_id": "fm-state_files-orphaned-write-lock",
    });
    if let Some(mode) = lock_mode_octal(lock_path)
        && let Some(map) = details.as_object_mut()
    {
        map.insert("mode_octal".to_string(), serde_json::json!(mode));
    }

    serde_json::json!({
        "ok": false,
        "workspace_health": "degraded",
        "reliability_audit": {
            "source": "doctor.startup",
            "health": "degraded",
            "anomaly_count": 1,
            "anomalies": [{
                "code": "permissions.write_lock",
                "severity": "degraded",
                "message": message,
            }],
        },
        "checks": [{
            "name": "permissions.write_lock",
            "status": "warn",
            "message": message,
            "details": details,
        }],
    })
}

#[cfg(unix)]
fn lock_mode_octal(lock_path: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(lock_path)
        .ok()
        .map(|meta| format!("{:o}", meta.permissions().mode() & 0o777))
}

#[cfg(not(unix))]
fn lock_mode_octal(_lock_path: &Path) -> Option<String> {
    None
}

fn build_cli_overrides(cli: &Cli) -> config::CliOverrides {
    // `--lock-timeout` deliberately does NOT disable the fast path. The
    // timeout governs how long to wait *when a lock is required*, and a
    // strict read-only open acquires none. Mutating startup's automatic import
    // still takes the write lock and honors the timeout. Gating on it meant
    // any scripted caller that passed `--lock-timeout` silently lost lock-free
    // reads and serialized every read command behind an exclusive flock,
    // which shows up as spurious lock-timeout failures under parallel reads.
    let read_only_fast_open = !cli.no_db
        && !read_only_fast_open_disabled_for_cli()
        && supports_read_only_fast_open(&cli.command)
        && ((cli.no_auto_import && cli.no_auto_flush)
            || supports_auto_import_read_only_probe(&cli.command));

    let mut overrides = config::CliOverrides::default();
    overrides.db.clone_from(&cli.db);
    overrides.actor.clone_from(&cli.actor);
    // Only set bool overrides when the CLI flag was explicitly provided.
    // Eagerly setting Some(false) would override config-file values with the
    // CLI default, preventing users from setting these via config.
    overrides.json = cli.json.then_some(true);
    overrides.display_color = if cli.no_color { Some(false) } else { None };
    overrides.quiet = cli.quiet.then_some(true);
    overrides.allow_stale = cli.allow_stale.then_some(true);
    overrides.no_db = cli.no_db.then_some(true);
    overrides.no_daemon = cli.no_daemon.then_some(true);
    overrides.no_auto_flush = cli.no_auto_flush.then_some(true);
    overrides.no_auto_import = cli.no_auto_import.then_some(true);
    overrides.lock_timeout = cli.lock_timeout;
    overrides.mark_no_db_write_intent(no_db_jsonl_write_intent(&cli.command));
    overrides.read_only_fast_open = read_only_fast_open;
    overrides.read_only_storage = requires_read_only_storage(&cli.command);
    overrides
}

#[cfg(not(test))]
fn read_only_fast_open_disabled_for_cli() -> bool {
    std::env::var_os(DISABLE_READ_ONLY_FAST_OPEN_ENV)
        .as_deref()
        .is_some_and(read_only_fast_open_disable_value_is_truthy)
}

#[cfg(test)]
const fn read_only_fast_open_disabled_for_cli() -> bool {
    false
}

fn read_only_fast_open_disable_value_is_truthy(value: &OsStr) -> bool {
    matches!(
        value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// `BR_READ_ONLY` (GitHub #615): when set to anything but an explicit
/// "off" value, `br` runs only commands it knows to be read-only and
/// refuses every other one before discovering or opening the workspace.
const READ_ONLY_ENV: &str = "BR_READ_ONLY";

#[cfg(not(test))]
fn read_only_mode_requested() -> bool {
    std::env::var_os(READ_ONLY_ENV)
        .as_deref()
        .is_some_and(read_only_env_value_enables)
}

/// Unit tests must not inherit the guard from the environment running them.
#[cfg(test)]
const fn read_only_mode_requested() -> bool {
    false
}

/// A guard fails closed: only an empty value or an explicit "off" spelling
/// leaves it disabled, so a typo such as `BR_READ_ONLY=enabled` still guards.
fn read_only_env_value_enables(value: &OsStr) -> bool {
    !matches!(
        value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

/// The commands `BR_READ_ONLY` admits: those whose startup posture is
/// already read-only (no repair, import, flush or writer lock), and those
/// that never open the database. Anything else, including commands added
/// later, is refused.
const fn permitted_in_read_only_mode(cmd: &Commands) -> bool {
    match cmd {
        // Its startup is observational, but the MCP tools it serves write.
        #[cfg(feature = "mcp")]
        Commands::Serve(_) => false,
        Commands::Version(_)
        | Commands::Schema(_)
        | Commands::Capabilities(_)
        // Each `robot-docs` subcommand is admitted by name, so one added later
        // is refused until it is reviewed, like any other new command.
        | Commands::RobotDocs {
            command: beads_rust::cli::RobotDocsCommands::Guide(_),
        } => true,
        Commands::Completions(args) => args.output.is_none(),
        // `--bundle` writes an archive and `--selftest` runs a write lifecycle
        // in a scratch workspace. Like `completions --output`, a command that
        // writes files is refused even when it leaves the tracker alone.
        Commands::Doctor(args) if args.selftest || args.bundle.is_some() => false,
        // `--witness` alone hashes issues.jsonl and returns before SQLite is
        // opened. Combined with another mode it is refused here, not admitted
        // on the strength of the other mode's startup.
        Commands::Sync(args)
            if (args.witness || args.check.is_some())
                && args.stage.is_empty()
                && !(args.status
                    || args.flush_only
                    || args.import_only
                    || args.merge
                    || args.reconcile
                    || args.reconcile_additive
                    || args.migrate_source_repo_path) =>
        {
            true
        }
        _ => requires_read_only_storage(cmd),
    }
}

fn refuse_outside_read_only_mode(cmd: &Commands) -> Result<()> {
    if permitted_in_read_only_mode(cmd) {
        return Ok(());
    }
    Err(BeadsError::ValidationWithHint {
        field: READ_ONLY_ENV.to_string(),
        reason: format!(
            "{READ_ONLY_ENV} is set and this command can modify the workspace; it was \
             refused before the workspace was opened"
        ),
        hint: format!(
            "Use a read-only command (list, show, ready, search, dep list, sync --status, \
             doctor without --repair, --bundle or --selftest, or a --dry-run preview), or \
             run without {READ_ONLY_ENV}"
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use std::fs;
    use tempfile::TempDir;

    fn make_create_args() -> beads_rust::cli::CreateArgs {
        beads_rust::cli::CreateArgs {
            title: Some("test-title".to_string()),
            title_flag: None,
            type_: None,
            slug: None,
            priority: None,
            description: None,
            description_file: None,
            assignee: None,
            owner: None,
            acceptance_criteria: None,
            prerequisites: None,
            agent_context: None,
            labels: Vec::new(),
            parent: None,
            deps: Vec::new(),
            estimate: None,
            due: None,
            defer: None,
            external_ref: None,
            status: None,
            ephemeral: false,
            dry_run: false,
            silent: false,
            file: None,
            agent_name: None,
            harness: None,
            model: None,
        }
    }

    #[test]
    fn parse_global_flags_and_command() {
        let cli = Cli::parse_from(["br", "--json", "-vv", "list"]);
        assert!(cli.json);
        assert_eq!(cli.verbose, 2);
        assert!(!cli.quiet);
        assert!(matches!(cli.command, Commands::List(_)));
    }

    #[test]
    fn parse_create_title_positional() {
        let cli = Cli::parse_from(["br", "create", "FixBug"]);
        match cli.command {
            Commands::Create(args) => {
                assert_eq!(args.title.as_deref(), Some("FixBug"));
            }
            other => unreachable!("expected create command, got {other:?}"),
        }
    }

    #[test]
    fn human_error_color_respects_no_color_precedence() {
        assert!(
            should_color_human_errors(false, false, true),
            "interactive stderr should use color when no color controls are set"
        );
        assert!(
            !should_color_human_errors(true, false, true),
            "--no-color must suppress ANSI error output even on a TTY"
        );
        assert!(
            !should_color_human_errors(false, true, true),
            "NO_COLOR must suppress ANSI error output even on a TTY"
        );
        assert!(
            !should_color_human_errors(false, false, false),
            "non-terminal stderr should not receive ANSI error output"
        );
    }

    #[test]
    fn build_overrides_maps_flags() {
        let cli = Cli::parse_from([
            "br",
            "--json",
            "--no-color",
            "--allow-stale",
            "--no-db",
            "--no-auto-flush",
            "--lock-timeout",
            "2500",
            "list",
        ]);
        let overrides = build_cli_overrides(&cli);
        assert_eq!(overrides.json, Some(true));
        assert_eq!(overrides.display_color, Some(false));
        assert_eq!(overrides.allow_stale, Some(true));
        assert_eq!(overrides.no_db, Some(true));
        assert_eq!(overrides.no_auto_flush, Some(true));
        assert_eq!(overrides.lock_timeout, Some(2500));
    }

    #[test]
    fn build_overrides_omits_absent_startup_bool_flags() {
        let cli = Cli::parse_from(["br", "list"]);
        let overrides = build_cli_overrides(&cli);

        // Absent CLI bool flags must not produce Some(false) overrides — that
        // would silently clobber any config-file value (e.g. `sync.auto_flush:
        // false` would be ignored because the CLI's default `false` wins).
        assert_eq!(overrides.json, None);
        assert_eq!(overrides.quiet, None);
        assert_eq!(overrides.no_db, None);
        assert_eq!(overrides.no_daemon, None);
        assert_eq!(overrides.no_auto_flush, None);
        assert_eq!(overrides.no_auto_import, None);
        assert_eq!(overrides.allow_stale, None);
    }

    #[test]
    fn doctor_repair_startup_write_lock_fails_fast_by_default() {
        let ctx = StartupContext::empty(config::CliOverrides::default());
        let doctor_repair = Cli::parse_from(["br", "doctor", "--repair", "--dry-run"]);
        let doctor_read_only = Cli::parse_from(["br", "doctor"]);

        assert_eq!(
            ctx.startup_write_lock_timeout(&doctor_repair.command),
            Some(0),
            "doctor repair should try-lock by default so contention returns concurrency_lost quickly"
        );
        assert_eq!(
            ctx.startup_write_lock_timeout(&doctor_read_only.command),
            Some(beads_rust::sync::default_write_lock_timeout_ms()),
            "plain doctor should keep the normal startup lock timeout"
        );
    }

    #[test]
    fn doctor_repair_startup_write_lock_honors_explicit_timeout() {
        let cli = Cli::parse_from([
            "br",
            "--lock-timeout",
            "2500",
            "doctor",
            "--repair",
            "--dry-run",
        ]);
        let overrides = build_cli_overrides(&cli);
        let mut ctx = StartupContext::empty(overrides.clone());
        ctx.config = Some(overrides.as_layer());

        assert_eq!(ctx.startup_write_lock_timeout(&cli.command), Some(2500));
    }

    #[test]
    fn read_only_doctor_write_lock_payload_matches_detector_contract() {
        let temp = TempDir::new().expect("tempdir");
        let lock = temp.path().join(".beads/.write.lock");
        fs::create_dir_all(lock.parent().expect("lock parent")).expect("mkdir");
        fs::write(&lock, b"").expect("write lock");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&lock, fs::Permissions::from_mode(0o444)).expect("chmod");
        }

        let payload = read_only_doctor_write_lock_payload(
            &lock,
            "lock is not writable",
            "chmod u+w",
            "Failed to open write lock",
        );

        assert_eq!(payload["ok"], false);
        assert_eq!(payload["workspace_health"], "degraded");
        assert_eq!(payload["checks"][0]["name"], "permissions.write_lock");
        assert_eq!(payload["checks"][0]["status"], "warn");
        assert_eq!(
            payload["checks"][0]["details"]["finding_id"],
            "fm-state_files-orphaned-write-lock"
        );
        assert_eq!(
            payload["checks"][0]["details"]["startup_error"],
            "Failed to open write lock"
        );
        #[cfg(unix)]
        assert_eq!(payload["checks"][0]["details"]["mode_octal"], "444");
    }

    #[test]
    fn read_only_doctor_write_lock_diagnostic_only_catches_unwritable_regular_file() {
        let temp = TempDir::new().expect("tempdir");
        let beads_dir = temp.path().join(".beads");
        fs::create_dir_all(&beads_dir).expect("mkdir");
        let lock = beads_dir.join(".write.lock");
        fs::write(&lock, b"").expect("write lock");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&lock, fs::Permissions::from_mode(0o444)).expect("chmod");
        }
        let open_err = BeadsError::Config(format!(
            "Failed to open write lock at {}: Permission denied",
            lock.display()
        ));
        let timeout_err = BeadsError::WriteLockTimeout {
            role: "workspace write lock".to_string(),
            path_display: lock.display().to_string(),
            timeout_ms: 1,
            retryable: true,
        };

        #[cfg(unix)]
        assert!(is_unwritable_write_lock_open_error(&lock, &open_err));
        #[cfg(not(unix))]
        assert!(!is_unwritable_write_lock_open_error(&lock, &open_err));
        assert!(
            !is_unwritable_write_lock_open_error(&lock, &timeout_err),
            "lock contention must not be reported as permissions.write_lock"
        );
        assert!(
            !is_unwritable_write_lock_open_error(&beads_dir.join("missing.lock"), &open_err),
            "missing lock path must fall back to the original startup error"
        );

        let directory_lock = beads_dir.join("directory.lock");
        fs::create_dir(&directory_lock).expect("directory lock");
        assert!(
            !is_unwritable_write_lock_open_error(&directory_lock, &open_err),
            "non-file lock path belongs to the original startup error, not permissions.write_lock"
        );
    }

    #[test]
    fn read_only_doctor_live_write_lock_payload_is_typed_and_non_destructive() {
        let lock = PathBuf::from("/workspace/.beads/.write.lock");
        let payload = read_only_doctor_live_write_lock_payload(
            &lock,
            "lock is owned",
            "Timed out after 1ms waiting for write lock",
        );

        assert_eq!(payload["ok"], false);
        assert_eq!(payload["exit_code"], 5);
        assert_eq!(payload["code"], "concurrency_lost");
        assert_eq!(payload["inspection_state"], "not_started");
        assert!(
            payload.get("workspace_health").is_none(),
            "an uninspected workspace must not receive a health classification"
        );
        assert_eq!(payload["checks"][0]["name"], "write_lock");
        assert_eq!(payload["checks"][0]["status"], "warn");
        assert_eq!(payload["checks"][0]["details"]["reason"], "live_owner");
        assert_eq!(
            payload["checks"][0]["details"]["finding_id"],
            "fm-concurrency_primitives-orphaned-write-lock"
        );
        assert!(
            payload["checks"][0]["details"]["remediation"]
                .as_str()
                .is_some_and(|message| message.contains("do not move or delete"))
        );
    }

    #[test]
    fn read_only_doctor_live_write_lock_triage_payload_preserves_v1_contract() {
        let lock = PathBuf::from("/workspace/.beads/.write.lock");
        let payload = read_only_doctor_live_write_lock_triage_payload(
            &lock,
            "lock is owned",
            "Timed out after 1ms waiting for write lock",
        );

        assert_eq!(payload["schema_version"], "br.doctor.triage.v1");
        assert!(payload["summary"].is_string());
        assert!(payload["findings"].is_array());
        assert!(payload["actions_planned"].is_array());
        assert!(payload["recommended_command"].is_string());
        assert!(payload["capabilities_url"].is_string());
        assert!(payload["robot_docs_command"].is_string());
        assert_eq!(payload["quick_ref"]["healthy"], 0);
        assert_eq!(payload["quick_ref"]["warn"], 1);
        assert_eq!(payload["quick_ref"]["error"], 0);
        assert_eq!(
            payload["findings"][0]["id"],
            "fm-concurrency_primitives-orphaned-write-lock"
        );
        assert_eq!(payload["exit_code"], 5);
        assert_eq!(payload["code"], "concurrency_lost");
        assert_eq!(payload["inspection_state"], "not_started");
        assert_eq!(payload["reason"], "live_owner");
        assert!(
            payload.get("workspace_health").is_none(),
            "an uninspected workspace must not receive a health classification"
        );
    }

    #[test]
    fn read_only_doctor_unwritable_write_lock_triage_payload_preserves_v1_contract() {
        let lock = PathBuf::from("/workspace/.beads/.write.lock");
        let payload = read_only_doctor_write_lock_triage_payload(
            &lock,
            "lock is not writable",
            "chmod u+w /workspace/.beads/.write.lock",
            "Failed to open write lock: Permission denied",
        );

        assert_eq!(payload["schema_version"], "br.doctor.triage.v1");
        assert!(payload["summary"].is_string());
        assert!(payload["findings"].is_array());
        assert!(payload["actions_planned"].is_array());
        assert!(payload["recommended_command"].is_string());
        assert!(payload["capabilities_url"].is_string());
        assert!(payload["robot_docs_command"].is_string());
        assert_eq!(payload["quick_ref"]["healthy"], 0);
        assert_eq!(payload["quick_ref"]["warn"], 1);
        assert_eq!(payload["quick_ref"]["error"], 0);
        assert_eq!(
            payload["findings"][0]["id"],
            "fm-state_files-orphaned-write-lock"
        );
        assert_eq!(payload["findings"][0]["severity"], "P2");
        assert_eq!(payload["exit_code"], 1);
        assert_eq!(payload["code"], "findings_present");
        assert_eq!(payload["inspection_state"], "not_started");
        assert_eq!(payload["reason"], "owner_not_writable");
        assert!(
            payload["remediation"]
                .as_str()
                .is_some_and(|message| message.contains("chmod u+w"))
        );
        assert!(
            payload.get("workspace_health").is_none(),
            "an uninspected workspace must not receive a health classification"
        );
    }

    #[test]
    fn write_lock_contention_detection_is_path_scoped() {
        let lock = PathBuf::from("/workspace/.beads/.write.lock");
        let timeout = BeadsError::WriteLockTimeout {
            role: "workspace write lock".to_string(),
            path_display: lock.display().to_string(),
            timeout_ms: 1,
            retryable: true,
        };
        let other_lock = PathBuf::from("/other/.beads/.write.lock");
        let open_error = BeadsError::Config(format!(
            "Failed to open write lock at {}: Permission denied",
            lock.display()
        ));

        assert!(is_write_lock_contention_error(&lock, &timeout));
        assert!(!is_write_lock_contention_error(&other_lock, &timeout));
        assert!(!is_write_lock_contention_error(
            &PathBuf::from("/workspace/.beads/.write"),
            &timeout
        ));
        let other_authority = BeadsError::WriteLockTimeout {
            role: "JSONL-family write lock".to_string(),
            path_display: lock.display().to_string(),
            timeout_ms: 1,
            retryable: false,
        };
        assert!(!is_write_lock_contention_error(&lock, &other_authority));
        assert!(!is_write_lock_contention_error(&lock, &open_error));
    }

    #[test]
    fn read_only_fast_open_supports_explicit_opt_out_and_default_safe_probe() {
        let list = Cli::parse_from(["br", "list"]);
        assert!(build_cli_overrides(&list).read_only_fast_open);

        let list_with_lock_timeout = Cli::parse_from(["br", "--lock-timeout", "50", "list"]);
        assert!(build_cli_overrides(&list_with_lock_timeout).read_only_fast_open);

        let stats = Cli::parse_from(["br", "stats"]);
        assert!(!build_cli_overrides(&stats).read_only_fast_open);

        let stats_no_auto = Cli::parse_from(["br", "--no-auto-import", "--no-auto-flush", "stats"]);
        assert!(build_cli_overrides(&stats_no_auto).read_only_fast_open);

        let stats_no_activity = Cli::parse_from(["br", "stats", "--no-activity"]);
        assert!(build_cli_overrides(&stats_no_activity).read_only_fast_open);

        let status = Cli::parse_from(["br", "status"]);
        assert!(!build_cli_overrides(&status).read_only_fast_open);

        let status_no_auto =
            Cli::parse_from(["br", "--no-auto-import", "--no-auto-flush", "status"]);
        assert!(build_cli_overrides(&status_no_auto).read_only_fast_open);

        let status_no_activity = Cli::parse_from(["br", "status", "--no-activity"]);
        assert!(build_cli_overrides(&status_no_activity).read_only_fast_open);

        let sync_status = Cli::parse_from(["br", "sync", "--status"]);
        assert!(build_cli_overrides(&sync_status).read_only_fast_open);

        let sync_reconcile_dry_run = Cli::parse_from(["br", "sync", "--reconcile", "--dry-run"]);
        assert!(
            build_cli_overrides(&sync_reconcile_dry_run).read_only_fast_open,
            "the reconcile planner is observational and must not wait behind the writer lock"
        );

        let sync_reconcile_apply = Cli::parse_from(["br", "sync", "--reconcile"]);
        assert!(!build_cli_overrides(&sync_reconcile_apply).read_only_fast_open);

        let sync_flush = Cli::parse_from(["br", "sync", "--flush-only"]);
        assert!(!build_cli_overrides(&sync_flush).read_only_fast_open);

        let sync_import = Cli::parse_from(["br", "sync", "--import-only"]);
        assert!(!build_cli_overrides(&sync_import).read_only_fast_open);

        let ready = Cli::parse_from(["br", "--no-auto-import", "--no-auto-flush", "ready"]);
        assert!(build_cli_overrides(&ready).read_only_fast_open);
    }

    #[test]
    fn read_only_intent_covers_commands_without_fast_open_optimization() {
        let reads: &[&[&str]] = &[
            &["br", "info", "--json"],
            &[
                "br",
                "info",
                "--json",
                "--no-auto-import",
                "--no-auto-flush",
            ],
            &["br", "where"],
            &["br", "stats"],
            &["br", "status"],
            &["br", "lint", "demo-1"],
            &["br", "label", "list", "demo-1"],
            &["br", "config", "get", "compact_model"],
            &["br", "config", "list"],
            &["br", "gate", "list", "demo-1"],
            &["br", "capacity", "exemptions"],
            &["br", "audit", "summary"],
            &["br", "epic", "close-eligible", "--dry-run"],
            &["br", "create", "preview", "--dry-run"],
            &["br", "delete", "demo-1", "--dry-run"],
            &["br", "sync", "--migrate-source-repo-path"],
            &["br", "sync", "--reconcile-additive"],
        ];
        for args in reads {
            let cli = Cli::parse_from(*args);
            assert!(
                build_cli_overrides(&cli).read_only_storage,
                "{args:?} must not authorize schema repair or writable fallback"
            );
        }
        let writes: &[&[&str]] = &[
            &["br", "create", "new issue"],
            &["br", "config", "set", "compact_model=example"],
            &["br", "query", "delete", "saved"],
            &["br", "sync", "--import-only"],
            &["br", "sync", "--flush-only"],
            &[
                "br",
                "sync",
                "--migrate-source-repo-path",
                "--apply",
                "--expect-plan-sha256",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ],
            &["br", "doctor", "migrate-schema", "heal"],
        ];
        for args in writes {
            let cli = Cli::parse_from(*args);
            assert!(
                !build_cli_overrides(&cli).read_only_storage,
                "{args:?} has explicit mutation intent"
            );
        }
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn serve_startup_is_observational_without_relaxing_pending_merge_admission() {
        let cli = Cli::parse_from(["br", "serve"]);
        assert!(build_cli_overrides(&cli).read_only_storage);
        assert!(!should_auto_import(&cli.command));
        assert!(!is_mutating_command(&cli.command));
        assert_eq!(
            pending_merge_startup_disposition(&cli.command),
            PendingMergeStartupDisposition::Refuse,
        );
    }

    #[test]
    fn read_startup_freshness_never_grants_import_authority() {
        let beads_dir = Path::new("tracker/.beads");
        for argv in [
            vec!["br", "list"],
            vec!["br", "stats"],
            vec!["br", "status"],
            vec!["br", "show", "bd-1"],
            vec!["br", "lint", "bd-1"],
        ] {
            let cli = Cli::parse_from(argv);
            let overrides = build_cli_overrides(&cli);
            assert!(should_auto_import(&cli.command));
            assert!(!should_acquire_startup_write_lock(
                needs_write_lock(&cli.command),
                true,
                overrides.read_only_fast_open || overrides.read_only_storage,
            ));
            assert!(
                !resolve_auto_import_probe(Ok(false), overrides.read_only_storage, beads_dir)
                    .unwrap()
            );

            let changed =
                resolve_auto_import_probe(Ok(true), overrides.read_only_storage, beads_dir)
                    .expect_err("content changes require explicit synchronization");
            assert!(matches!(&changed, BeadsError::SyncConflict { .. }));
            let message = changed.to_string();
            for instruction in ["br sync --import-only", "--allow-stale", "--no-auto-import"] {
                assert!(message.contains(instruction), "{message}");
            }

            let error = resolve_auto_import_probe(
                Err(BeadsError::Config("JSONL source is unreadable".to_string())),
                overrides.read_only_storage,
                beads_dir,
            )
            .expect_err("probe failure cannot authorize a writable retry");
            assert!(matches!(
                error,
                BeadsError::Config(message) if message == "JSONL source is unreadable"
            ));
        }
    }

    #[test]
    fn mutation_startup_retains_automatic_import_and_protected_retry() {
        let cli = Cli::parse_from(["br", "create", "New work"]);
        let overrides = build_cli_overrides(&cli);
        let beads_dir = Path::new("tracker/.beads");
        assert!(should_auto_import(&cli.command));
        assert!(!overrides.read_only_storage);
        assert!(should_acquire_startup_write_lock(
            needs_write_lock(&cli.command),
            true,
            overrides.read_only_fast_open || overrides.read_only_storage,
        ));
        for pending in [false, true] {
            assert_eq!(
                resolve_auto_import_probe(Ok(pending), overrides.read_only_storage, beads_dir)
                    .unwrap(),
                pending
            );
        }
        assert!(
            resolve_auto_import_probe(
                Err(BeadsError::Config("probe must be repeated".to_string())),
                overrides.read_only_storage,
                beads_dir,
            )
            .unwrap()
        );
    }

    #[test]
    fn previews_do_not_authorize_startup_sync_or_mutation() {
        for args in [
            vec!["br", "create", "preview", "--dry-run"],
            vec!["br", "delete", "demo-1", "--dry-run"],
            vec!["br", "epic", "close-eligible", "--dry-run"],
        ] {
            let cli = Cli::parse_from(args);
            assert!(requires_read_only_storage(&cli.command));
            assert!(!is_mutating_command(&cli.command));
            assert!(!no_db_jsonl_write_intent(&cli.command));
            assert!(!should_auto_import(&cli.command));
        }
    }

    #[test]
    fn database_authority_reads_cannot_substitute_a_jsonl_projection() {
        for args in [
            vec!["br", "query", "list"],
            vec!["br", "query", "run", "saved"],
            vec!["br", "sync", "--status"],
            vec!["br", "sync", "--reconcile", "--dry-run"],
            vec!["br", "audit", "summary"],
        ] {
            let cli = Cli::parse_from(args);
            assert!(requires_read_only_storage(&cli.command));
            assert!(!supports_stale_jsonl_fallback(&cli.command));
        }
        for args in [vec!["br", "list"], vec!["br", "show", "demo-1"]] {
            let cli = Cli::parse_from(args);
            assert!(supports_stale_jsonl_fallback(&cli.command));
        }
    }

    #[test]
    fn legacy_diagnostics_inspect_original_database_without_schema_heal() {
        for args in [
            vec!["br", "info", "--schema", "--json"],
            vec!["br", "where"],
            vec!["br", "config", "get", "compact_model"],
            vec!["br", "config", "list"],
        ] {
            let cli = Cli::parse_from(args);
            assert!(inspects_legacy_database_without_recovery(&cli.command));
            assert!(requires_read_only_storage(&cli.command));
            assert!(!should_auto_import(&cli.command));
            let overrides = build_cli_overrides(&cli);
            assert!(!should_acquire_startup_write_lock(
                needs_write_lock(&cli.command),
                false,
                overrides.read_only_fast_open || overrides.read_only_storage,
            ));
        }
        let list = Cli::parse_from(["br", "list"]);
        assert!(!inspects_legacy_database_without_recovery(&list.command));
    }

    #[test]
    fn read_only_fast_open_classifies_auxiliary_read_and_write_commands() {
        let changelog = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "changelog",
            "--json",
        ]);
        assert!(build_cli_overrides(&changelog).read_only_fast_open);

        let comments_list = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "comments",
            "list",
            "bd-abc",
        ]);
        assert!(build_cli_overrides(&comments_list).read_only_fast_open);

        let comments_shorthand = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "comments",
            "bd-abc",
        ]);
        assert!(build_cli_overrides(&comments_shorthand).read_only_fast_open);

        let label_list_all = Cli::parse_from(["br", "label", "list-all"]);
        assert!(build_cli_overrides(&label_list_all).read_only_fast_open);

        let label_list_unique = Cli::parse_from(["br", "label", "list"]);
        assert!(build_cli_overrides(&label_list_unique).read_only_fast_open);

        let count = Cli::parse_from(["br", "count", "--by", "status"]);
        assert!(build_cli_overrides(&count).read_only_fast_open);

        let label_list_issue = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "label",
            "list",
            "bd-abc",
        ]);
        assert!(!build_cli_overrides(&label_list_issue).read_only_fast_open);

        let comments_no_auto_import =
            Cli::parse_from(["br", "--no-auto-import", "comments", "list", "bd-abc"]);
        assert!(build_cli_overrides(&comments_no_auto_import).read_only_fast_open);

        let mutating = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "create",
            "write path",
        ]);
        assert!(!build_cli_overrides(&mutating).read_only_fast_open);

        let label_add = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "label",
            "add",
            "bd-abc",
            "--label",
            "bug",
        ]);
        assert!(!build_cli_overrides(&label_add).read_only_fast_open);

        let comments_add = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "comments",
            "add",
            "bd-abc",
            "write path",
        ]);
        assert!(!build_cli_overrides(&comments_add).read_only_fast_open);
    }

    #[test]
    fn read_only_fast_open_disable_env_parser_is_conservative() {
        for value in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(
                read_only_fast_open_disable_value_is_truthy(OsStr::new(value)),
                "{value:?} should disable read-only fast-open"
            );
        }

        for value in ["", "0", "false", "off", "no", "maybe"] {
            assert!(
                !read_only_fast_open_disable_value_is_truthy(OsStr::new(value)),
                "{value:?} should not disable read-only fast-open"
            );
        }
    }

    #[test]
    fn default_read_commands_fast_open_only_for_safe_auto_import_probe() {
        let ready = Cli::parse_from(["br", "ready"]);
        assert!(build_cli_overrides(&ready).read_only_fast_open);

        let blocked = Cli::parse_from(["br", "blocked"]);
        assert!(build_cli_overrides(&blocked).read_only_fast_open);

        let show = Cli::parse_from(["br", "show", "br-123"]);
        assert!(build_cli_overrides(&show).read_only_fast_open);

        let comments_list = Cli::parse_from(["br", "comments", "list", "br-123"]);
        assert!(build_cli_overrides(&comments_list).read_only_fast_open);

        let search = Cli::parse_from(["br", "search", "needle"]);
        assert!(build_cli_overrides(&search).read_only_fast_open);

        let stale = Cli::parse_from(["br", "stale"]);
        assert!(build_cli_overrides(&stale).read_only_fast_open);

        let lint = Cli::parse_from(["br", "lint"]);
        assert!(build_cli_overrides(&lint).read_only_fast_open);

        let lint_issue = Cli::parse_from(["br", "lint", "br-123"]);
        assert!(!build_cli_overrides(&lint_issue).read_only_fast_open);

        let changelog = Cli::parse_from(["br", "changelog"]);
        assert!(build_cli_overrides(&changelog).read_only_fast_open);

        let graph = Cli::parse_from(["br", "graph", "--all"]);
        assert!(build_cli_overrides(&graph).read_only_fast_open);

        let orphans = Cli::parse_from(["br", "orphans"]);
        assert!(
            !build_cli_overrides(&orphans).read_only_fast_open,
            "bare orphans owns a command-local auto-import and cannot receive preopened fast storage"
        );

        let epic_status = Cli::parse_from(["br", "epic", "status"]);
        assert!(build_cli_overrides(&epic_status).read_only_fast_open);

        let dep_tree = Cli::parse_from(["br", "dep", "tree", "br-123"]);
        assert!(build_cli_overrides(&dep_tree).read_only_fast_open);

        let dep_list = Cli::parse_from(["br", "dep", "list", "br-123"]);
        assert!(build_cli_overrides(&dep_list).read_only_fast_open);

        let dep_cycles = Cli::parse_from(["br", "dep", "cycles"]);
        assert!(build_cli_overrides(&dep_cycles).read_only_fast_open);

        let query_run = Cli::parse_from(["br", "query", "run", "mine", "--format", "json"]);
        assert!(build_cli_overrides(&query_run).read_only_fast_open);

        let query_list = Cli::parse_from(["br", "query", "list"]);
        assert!(build_cli_overrides(&query_list).read_only_fast_open);
    }

    #[test]
    fn read_only_fast_open_covers_read_only_query_commands() {
        let query_run = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "query",
            "run",
            "mine",
            "--format",
            "json",
        ]);
        assert!(build_cli_overrides(&query_run).read_only_fast_open);

        let query_list =
            Cli::parse_from(["br", "--no-auto-import", "--no-auto-flush", "query", "list"]);
        assert!(build_cli_overrides(&query_list).read_only_fast_open);

        let no_auto_import_only =
            Cli::parse_from(["br", "--no-auto-import", "query", "run", "mine"]);
        assert!(build_cli_overrides(&no_auto_import_only).read_only_fast_open);

        let query_save = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "query",
            "save",
            "mine",
            "--status",
            "open",
        ]);
        assert!(!build_cli_overrides(&query_save).read_only_fast_open);

        let query_delete = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "query",
            "delete",
            "mine",
        ]);
        assert!(!build_cli_overrides(&query_delete).read_only_fast_open);
    }

    #[test]
    fn read_only_fast_open_covers_lint_command() {
        let lint = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "lint",
            "--json",
        ]);
        assert!(build_cli_overrides(&lint).read_only_fast_open);
    }

    #[test]
    fn read_only_fast_open_covers_epic_status_only() {
        let status = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "epic",
            "status",
        ]);
        assert!(build_cli_overrides(&status).read_only_fast_open);

        let close_eligible = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "epic",
            "close-eligible",
            "--dry-run",
        ]);
        assert!(!build_cli_overrides(&close_eligible).read_only_fast_open);
    }

    #[test]
    fn read_only_fast_open_covers_graph_and_read_only_dep_commands() {
        let dep_tree = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "dep",
            "tree",
            "bd-abc",
        ]);
        assert!(build_cli_overrides(&dep_tree).read_only_fast_open);

        let dep_cycles =
            Cli::parse_from(["br", "--no-auto-import", "--no-auto-flush", "dep", "cycles"]);
        assert!(build_cli_overrides(&dep_cycles).read_only_fast_open);

        let graph_all = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "graph",
            "--all",
        ]);
        assert!(build_cli_overrides(&graph_all).read_only_fast_open);

        let dep_add = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "dep",
            "add",
            "bd-abc",
            "bd-def",
        ]);
        assert!(!build_cli_overrides(&dep_add).read_only_fast_open);

        let dep_import = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "dep",
            "import",
            "edges.jsonl",
        ]);
        assert!(!build_cli_overrides(&dep_import).read_only_fast_open);
    }

    #[test]
    fn read_only_fast_open_covers_non_fix_orphans_scan() {
        let orphans = Cli::parse_from(["br", "--no-auto-import", "--no-auto-flush", "orphans"]);
        assert!(build_cli_overrides(&orphans).read_only_fast_open);

        let orphans_json = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "orphans",
            "--json",
        ]);
        assert!(build_cli_overrides(&orphans_json).read_only_fast_open);

        let orphans_fix = Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "orphans",
            "--fix",
        ]);
        assert!(!build_cli_overrides(&orphans_fix).read_only_fast_open);
    }

    #[test]
    fn read_only_fast_open_defers_startup_write_lock_until_fallback() {
        assert!(
            !should_acquire_startup_write_lock(true, false, true),
            "read-only fast-open commands try the current-schema read-only DB before joining the writer lock path"
        );
        assert!(
            !should_acquire_startup_write_lock(true, true, true),
            "auto-import probes can use read-only fast-open first; fast-open misses reacquire the lock before writable fallback"
        );
        assert!(
            should_acquire_startup_write_lock(false, true, false),
            "non-fast-open DB-family commands must keep the startup lock"
        );
    }

    #[test]
    fn initialized_non_database_command_skips_startup_authority_and_pending_gate() {
        let command = Cli::parse_from(["br", "completions", "bash"]).command;

        assert!(
            !needs_write_lock(&command),
            "completion generation never opens the workspace database"
        );
        assert!(
            !should_acquire_startup_write_lock(
                needs_write_lock(&command),
                should_preopen_storage(true, false),
                false,
            ),
            "an initialized cwd must not make a non-database command enter the live DB gate"
        );
    }

    #[test]
    fn read_only_no_db_command_remains_database_lock_free() {
        let command = Cli::parse_from(["br", "--no-db", "list"]).command;
        let jsonl_write = no_db_jsonl_write_intent(&command);

        assert!(
            !jsonl_write,
            "read-only list must not claim JSONL write intent"
        );
        assert!(
            !startup_database_authority_required(
                true,
                should_acquire_startup_write_lock(needs_write_lock(&command), false, false),
                jsonl_write,
                false,
            ),
            "read-only no-DB commands must not join the database writer lock path"
        );
    }

    #[test]
    fn file_only_pending_mutation_still_acquires_database_authority_for_gate() {
        let command = Cli::parse_from(["br", "config", "edit"]).command;
        assert!(
            !needs_write_lock(&command),
            "config edit does not ordinarily open the database"
        );
        let gate_required =
            pending_merge_startup_disposition(&command) == PendingMergeStartupDisposition::Refuse;
        assert!(gate_required, "config edit can redirect merge-owned paths");
        for no_db in [false, true] {
            assert!(
                startup_database_authority_required(no_db, false, false, gate_required),
                "pending-state refusal must acquire authority even when no_db={no_db}"
            );
        }
    }

    #[test]
    fn no_db_write_inspector_allows_exact_missing_database_without_creating_it() {
        let temp = TempDir::new().unwrap();
        let beads_dir = temp.path().join(".beads");
        fs::create_dir_all(&beads_dir).unwrap();
        let db_path = beads_dir.join("beads.db");
        let jsonl_path = beads_dir.join("issues.jsonl");
        let authority = Arc::new(
            beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                &beads_dir,
                &db_path,
                Some(1_000),
            )
            .unwrap(),
        );

        assert!(
            inspect_pending_sync_merge_for_startup_under_authority(&db_path, &authority)
                .unwrap()
                .is_none(),
            "an exact missing DB cannot contain a pending receipt"
        );
        assert!(
            !db_path.exists(),
            "inspection must not initialize a database in genuine no-DB mode"
        );

        fs::write(&jsonl_path, b"{\"id\":\"br-no-db\"}\n").unwrap();
        assert_eq!(
            fs::read(&jsonl_path).unwrap(),
            b"{\"id\":\"br-no-db\"}\n",
            "missing-DB classification must permit ordinary no-DB JSONL work"
        );
        assert!(!db_path.exists());
    }

    #[test]
    fn startup_advisory_allows_exact_missing_database() {
        let temp = TempDir::new().unwrap();
        let db_path = temp.path().join("beads.db");

        assert!(
            inspect_pending_sync_merge_for_startup(temp.path(), &db_path)
                .unwrap()
                .is_none(),
            "a JSONL-only checkout must be allowed to initialize its database"
        );
        assert!(
            !db_path.exists(),
            "advisory inspection must remain read-only"
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn fast_open_import_reprobe_rechecks_freshness_and_pending_receipt_under_authority() {
        let temp = TempDir::new().expect("tempdir");
        let beads_dir = temp.path().join(".beads");
        fs::create_dir_all(&beads_dir).expect("create beads dir");

        let bootstrap = config::open_storage_with_cli(&beads_dir, &config::CliOverrides::default())
            .expect("bootstrap storage");
        let paths = bootstrap.paths.clone();
        drop(bootstrap);

        let fast_overrides = build_cli_overrides(&Cli::parse_from(["br", "ready"]));
        let mut fast_storage =
            Some(config::open_storage_with_cli(&beads_dir, &fast_overrides).expect("fast storage"));
        let authority = Arc::new(
            beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                &beads_dir,
                &paths.db_path,
                Some(1_000),
            )
            .expect("database authority"),
        );
        assert!(matches!(
            reopen_and_reprobe_fast_open_auto_import_under_authority(
                &mut fast_storage,
                &paths,
                &fast_overrides,
                &authority,
                false,
            )
            .expect("current reprobe"),
            FastOpenAutoImportReprobe::Current
        ));

        fs::write(&paths.jsonl_path, b"{\"id\":\"br-new\"}\n").expect("write newer JSONL");
        assert!(matches!(
            reopen_and_reprobe_fast_open_auto_import_under_authority(
                &mut fast_storage,
                &paths,
                &fast_overrides,
                &authority,
                false,
            )
            .expect("stale reprobe"),
            FastOpenAutoImportReprobe::ImportRequired
        ));
        drop(authority);
        drop(fast_storage);

        let mut writable =
            config::open_storage_with_cli(&beads_dir, &config::CliOverrides::default())
                .expect("writable storage");
        writable
            .storage
            .set_metadata("sync_merge_pending_v1", "legacy-receipt")
            .expect("plant pending receipt");
        drop(writable);

        let mut fast_storage =
            Some(config::open_storage_with_cli(&beads_dir, &fast_overrides).expect("fast storage"));
        let authority = Arc::new(
            beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                &beads_dir,
                &paths.db_path,
                Some(1_000),
            )
            .expect("database authority"),
        );
        let pending_reprobe = reopen_and_reprobe_fast_open_auto_import_under_authority(
            &mut fast_storage,
            &paths,
            &fast_overrides,
            &authority,
            false,
        )
        .expect("pending reprobe");
        assert!(matches!(
            &pending_reprobe,
            FastOpenAutoImportReprobe::Pending(_)
        ));

        let mut dispatch_overrides = fast_overrides.clone();
        dispatch_overrides.read_only_fast_open = false;
        let mut pending_ctx = StartupContext::empty(fast_overrides.clone());
        pending_ctx.overrides.read_only_fast_open = false;
        let mut deferred_warning = None;
        let should_attempt_auto_import = apply_fast_open_auto_import_reprobe(
            pending_reprobe,
            false,
            &mut deferred_warning,
            &mut dispatch_overrides,
            &mut pending_ctx.overrides,
        );

        assert!(!should_attempt_auto_import);
        let pending_warning = deferred_warning
            .take()
            .expect("the protected warning must be retained for emission after authority release");
        assert_eq!(pending_warning.condition_name(), "legacy");
        assert_eq!(pending_warning.metadata_key, "sync_merge_pending_v1");
        for forced in [&dispatch_overrides, &pending_ctx.overrides] {
            assert_eq!(forced.no_auto_import, Some(true));
            assert_eq!(forced.no_auto_flush, Some(true));
            assert!(forced.read_only_fast_open);
        }
        assert!(!apply_fast_open_auto_import_reprobe(
            FastOpenAutoImportReprobe::Pending(pending_warning),
            true,
            &mut deferred_warning,
            &mut dispatch_overrides,
            &mut pending_ctx.overrides,
        ));
        assert!(
            deferred_warning.is_none(),
            "an advisory warning already emitted before locking must not be queued again"
        );
    }

    #[test]
    fn fast_open_import_reprobe_current_and_pending_release_authority_before_reading() {
        for pending in [false, true] {
            let temp = TempDir::new().expect("tempdir");
            let beads_dir = temp.path().join(".beads");
            fs::create_dir_all(&beads_dir).expect("create beads dir");
            let mut bootstrap =
                config::open_storage_with_cli(&beads_dir, &config::CliOverrides::default())
                    .expect("bootstrap storage");
            bootstrap
                .storage
                .set_metadata("fast_open_reprobe_marker", "advisory")
                .expect("mark advisory generation");
            let paths = bootstrap.paths.clone();
            drop(bootstrap);

            let fast_overrides = build_cli_overrides(&Cli::parse_from(["br", "ready"]));
            let mut fast_storage = Some(
                config::open_storage_with_cli(&beads_dir, &fast_overrides)
                    .expect("advisory read snapshot"),
            );
            // A previous writer can change freshness or publish a pending
            // receipt after the advisory read but before this reader owns
            // authority. Both protected no-import outcomes need a handoff.
            let mut writer_overrides = config::CliOverrides::default();
            writer_overrides.lock_timeout = Some(100);
            let mut previous_writer = config::open_storage_with_cli(&beads_dir, &writer_overrides)
                .expect("previous writer");
            previous_writer
                .storage
                .set_metadata("fast_open_reprobe_marker", "protected")
                .expect("mark protected generation");
            if pending {
                previous_writer
                    .storage
                    .set_metadata("sync_merge_pending_v1", "legacy-receipt")
                    .expect("publish pending receipt");
            }
            drop(previous_writer);
            let authority = Arc::new(
                beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                    &beads_dir,
                    &paths.db_path,
                    Some(1_000),
                )
                .expect("protected reprobe authority"),
            );
            let outcome = reopen_and_reprobe_fast_open_auto_import_under_authority(
                &mut fast_storage,
                &paths,
                &fast_overrides,
                &authority,
                false,
            )
            .expect("protected reprobe");
            assert!(matches!(
                (pending, outcome),
                (false, FastOpenAutoImportReprobe::Current)
                    | (true, FastOpenAutoImportReprobe::Pending(_))
            ));
            drop(authority);
            assert!(
                beads_rust::sync::blocking_write_lock_with_timeout(&beads_dir, Some(0)).is_err(),
                "the protected snapshot still owns the startup lock before handoff"
            );

            let reader = fast_storage
                .take()
                .expect("protected snapshot retained")
                .finish_read_only_startup()
                .expect("protected no-import handoff");
            let _next_writer = beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                &beads_dir,
                &paths.db_path,
                Some(100),
            )
            .expect("the next writer acquires authority while the reader remains alive");
            assert_eq!(
                reader
                    .storage
                    .get_metadata("fast_open_reprobe_marker")
                    .unwrap()
                    .as_deref(),
                Some("protected"),
                "handoff must preserve the protected generation, not the advisory snapshot"
            );
            assert_eq!(
                reader
                    .storage
                    .get_metadata("sync_merge_pending_v1")
                    .unwrap()
                    .as_deref(),
                pending.then_some("legacy-receipt"),
                "releasing authority must not resolve or erase a pending receipt"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    #[allow(clippy::too_many_lines)]
    fn fast_open_import_reprobe_reopens_the_canonical_database_inode() {
        use std::os::unix::fs::MetadataExt;

        let temp = TempDir::new().expect("tempdir");
        let beads_dir = temp.path().join(".beads");
        fs::create_dir_all(&beads_dir).expect("create beads dir");

        let mut bootstrap =
            config::open_storage_with_cli(&beads_dir, &config::CliOverrides::default())
                .expect("bootstrap storage");
        bootstrap
            .storage
            .set_metadata("fast_open_inode_marker", "old")
            .expect("mark original database");
        let paths = bootstrap.paths.clone();
        drop(bootstrap);

        let original_inode = fs::metadata(&paths.db_path)
            .expect("original metadata")
            .ino();
        let fast_overrides = build_cli_overrides(&Cli::parse_from(["br", "ready"]));
        let mut fast_storage = Some(
            config::open_storage_with_cli(&beads_dir, &fast_overrides)
                .expect("open original database read-only"),
        );

        // Prepare the new family independently before publishing it over the
        // old generation, as the production repair and rebuild paths do.
        let replacement_dir = temp.path().join("replacement");
        fs::create_dir(&replacement_dir).expect("create replacement directory");
        let mut replacement =
            beads_rust::storage::SqliteStorage::open(&replacement_dir.join("beads.db"))
                .expect("create staged replacement");
        replacement
            .set_metadata("fast_open_inode_marker", "replacement")
            .expect("mark replacement database");
        drop(replacement);

        // Displace the whole database family, not just the main file: since
        // fsqlite 0.3.15 every open leaves `-shm` (and `-wal`, `-wal-cert`)
        // beside the database, and a fresh database cannot be created next to
        // sidecars that belong to the displaced inode. Production replacement
        // paths (JSONL rebuild, doctor repair) move the family as a unit too.
        let displaced_path = beads_dir.join("beads.displaced.db");
        for entry in fs::read_dir(&beads_dir).expect("list beads dir") {
            let entry = entry.expect("dir entry");
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(suffix) = name.strip_prefix("beads.db").filter(|s| !s.is_empty()) {
                fs::rename(
                    entry.path(),
                    beads_dir.join(format!("beads.displaced.db{suffix}")),
                )
                .expect("displace database sidecar");
            }
        }
        fs::rename(&paths.db_path, &displaced_path).expect("displace original database");
        for entry in fs::read_dir(&replacement_dir).expect("list replacement directory") {
            let entry = entry.expect("replacement entry");
            if entry.file_name().to_string_lossy().starts_with("beads.db") {
                fs::rename(entry.path(), beads_dir.join(entry.file_name()))
                    .expect("publish replacement family member");
            }
        }
        assert_ne!(
            fs::metadata(&paths.db_path)
                .expect("replacement metadata")
                .ino(),
            original_inode,
            "the canonical pathname must name a different inode"
        );
        assert_eq!(
            fs::metadata(&displaced_path)
                .expect("displaced metadata")
                .ino(),
            original_inode,
            "the original inode must remain available"
        );

        let authority = Arc::new(
            beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                &beads_dir,
                &paths.db_path,
                Some(1_000),
            )
            .expect("database authority"),
        );
        assert!(matches!(
            reopen_and_reprobe_fast_open_auto_import_under_authority(
                &mut fast_storage,
                &paths,
                &fast_overrides,
                &authority,
                false,
            )
            .expect("canonical reprobe"),
            FastOpenAutoImportReprobe::Current
        ));
        assert_eq!(
            fast_storage
                .as_ref()
                .expect("canonical storage retained")
                .storage
                .get_metadata("fast_open_inode_marker")
                .expect("read canonical marker")
                .as_deref(),
            Some("replacement"),
            "the protected reprobe must replace the pre-lock orphaned handle"
        );
        drop(authority);
        let mut reader = fast_storage
            .take()
            .expect("canonical snapshot retained")
            .finish_read_only_startup()
            .expect("canonical snapshot handoff");
        let mut writer_overrides = config::CliOverrides::default();
        writer_overrides.lock_timeout = Some(100);
        let mut next_writer = config::open_storage_with_cli(&beads_dir, &writer_overrides)
            .expect("a writer can reopen the replacement while the read snapshot remains alive");
        next_writer
            .storage
            .set_metadata("fast_open_inode_marker", "after-handoff")
            .expect("write to the current canonical generation");
        assert_eq!(
            next_writer
                .storage
                .get_metadata("fast_open_inode_marker")
                .unwrap()
                .as_deref(),
            Some("after-handoff")
        );
        assert_eq!(
            reader
                .storage
                .get_metadata("fast_open_inode_marker")
                .unwrap()
                .as_deref(),
            Some("replacement"),
            "the detached reader must keep its protected replacement snapshot"
        );
        assert!(
            reader
                .storage
                .set_metadata("fast_open_inode_marker", "forbidden")
                .is_err(),
            "the handoff must not leave a writable handle to either database generation"
        );
    }

    #[test]
    fn fast_open_import_reprobe_retains_frozen_jsonl_route_during_metadata_drift() {
        let temp = TempDir::new().expect("tempdir");
        let beads_dir = temp.path().join(".beads");
        fs::create_dir_all(&beads_dir).expect("create beads dir");
        let metadata_path = beads_dir.join("metadata.json");
        fs::write(
            &metadata_path,
            r#"{"database":"beads.db","jsonl_export":"first.jsonl"}"#,
        )
        .expect("write initial metadata");

        let bootstrap = config::open_storage_with_cli(&beads_dir, &config::CliOverrides::default())
            .expect("bootstrap storage");
        let paths = bootstrap.paths.clone();
        drop(bootstrap);
        fs::write(&paths.jsonl_path, b"{\"id\":\"br-route-drift\"}\n")
            .expect("write first routed JSONL");

        let fast_overrides = build_cli_overrides(&Cli::parse_from(["br", "ready"]));
        let mut fast_storage =
            Some(config::open_storage_with_cli(&beads_dir, &fast_overrides).expect("fast storage"));
        let authority = Arc::new(
            beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                &beads_dir,
                &paths.db_path,
                Some(1_000),
            )
            .expect("database authority"),
        );
        fs::write(
            &metadata_path,
            r#"{"database":"beads.db","jsonl_export":"second.jsonl"}"#,
        )
        .expect("rewrite metadata route");

        let reprobe = reopen_and_reprobe_fast_open_auto_import_under_authority(
            &mut fast_storage,
            &paths,
            &fast_overrides,
            &authority,
            false,
        )
        .expect("protected reopen must use the frozen startup snapshot");
        assert!(matches!(reprobe, FastOpenAutoImportReprobe::ImportRequired));
        assert!(
            fast_storage
                .as_ref()
                .is_some_and(|result| result.paths == paths),
            "metadata drift must not reroute the protected storage reopen"
        );
        assert!(!beads_dir.join("second.jsonl").exists());
    }

    #[test]
    fn fast_open_import_reprobe_propagates_jsonl_probe_errors() {
        let temp = TempDir::new().expect("tempdir");
        let beads_dir = temp.path().join(".beads");
        fs::create_dir_all(&beads_dir).expect("create beads dir");

        let bootstrap = config::open_storage_with_cli(&beads_dir, &config::CliOverrides::default())
            .expect("bootstrap storage");
        let paths = bootstrap.paths.clone();
        drop(bootstrap);
        fs::create_dir(&paths.jsonl_path).expect("plant non-regular JSONL path");

        let fast_overrides = build_cli_overrides(&Cli::parse_from(["br", "ready"]));
        let mut fast_storage =
            Some(config::open_storage_with_cli(&beads_dir, &fast_overrides).expect("fast storage"));
        let authority = Arc::new(
            beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                &beads_dir,
                &paths.db_path,
                Some(1_000),
            )
            .expect("database authority"),
        );

        let result = reopen_and_reprobe_fast_open_auto_import_under_authority(
            &mut fast_storage,
            &paths,
            &fast_overrides,
            &authority,
            false,
        );
        assert!(
            result.is_err(),
            "a non-regular JSONL path must remain an error after authority acquisition"
        );
    }

    #[test]
    fn no_db_write_inspector_refuses_legacy_and_malformed_receipts_without_writes() {
        for (key, value, expected_condition) in [
            ("sync_merge_pending_v1", "legacy-receipt", "legacy"),
            ("sync_merge_pending_v2", "{", "malformed"),
        ] {
            let temp = TempDir::new().unwrap();
            let beads_dir = temp.path().join(".beads");
            fs::create_dir_all(&beads_dir).unwrap();
            let db_path = beads_dir.join("beads.db");
            let jsonl_path = beads_dir.join("issues.jsonl");
            let mut storage = beads_rust::storage::SqliteStorage::open(&db_path).unwrap();
            storage.set_metadata(key, value).unwrap();
            drop(storage);
            fs::write(&jsonl_path, b"{\"id\":\"br-existing\"}\n").unwrap();
            let database_before = fs::read(&db_path).unwrap();
            let jsonl_before = fs::read(&jsonl_path).unwrap();
            let authority = Arc::new(
                beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                    &beads_dir,
                    &db_path,
                    Some(1_000),
                )
                .unwrap(),
            );

            let state =
                inspect_pending_sync_merge_for_startup_under_authority(&db_path, &authority)
                    .unwrap()
                    .expect("pending state must refuse no-DB writer");
            let err = pending_sync_merge_no_db_refusal_error(&state);

            assert_eq!(state.condition_name(), expected_condition);
            assert!(
                err.to_string().contains("without `--no-db`"),
                "refusal must direct the caller to DB-backed merge recovery: {err}"
            );
            assert_eq!(
                fs::read(&db_path).unwrap(),
                database_before,
                "{expected_condition} inspection changed database bytes"
            );
            assert_eq!(
                fs::read(&jsonl_path).unwrap(),
                jsonl_before,
                "{expected_condition} inspection changed JSONL bytes"
            );
        }
    }

    #[test]
    fn caller_write_lock_scope_is_path_specific() {
        let mut overrides = build_cli_overrides(&Cli::parse_from([
            "br",
            "--no-auto-import",
            "--no-auto-flush",
            "list",
        ]));
        let temp = TempDir::new().expect("tempdir");
        let beads_dir = temp.path().join("one").join(".beads");
        let other_dir = temp.path().join("two").join(".beads");
        std::fs::create_dir_all(&beads_dir).expect("create beads dir");
        let database_path = beads_dir.join("beads.db");
        let guard = Arc::new(
            beads_rust::sync::blocking_database_family_write_lock_with_timeout(
                &beads_dir,
                &database_path,
                Some(0),
            )
            .expect("lock database family"),
        );
        overrides.mark_database_family_lock_held(&beads_dir, &guard);

        assert!(overrides.holds_write_lock_for(&beads_dir));
        assert!(!overrides.holds_write_lock_for(&other_dir));
    }

    #[test]
    fn help_includes_core_commands() {
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("create"));
        assert!(help.contains("list"));
        assert!(help.contains("sync"));
        assert!(help.contains("ready"));
    }

    #[test]
    fn version_includes_name_and_version() {
        let version = Cli::command().render_version();
        assert!(version.contains("br"));
        assert!(version.contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn is_mutating_command_detects_mutations() {
        let create_cmd = Commands::Create(make_create_args());
        let list_cmd = Commands::List(beads_rust::cli::ListArgs::default());
        assert!(is_mutating_command(&create_cmd));
        assert!(!is_mutating_command(&list_cmd));
    }

    #[test]
    fn is_mutating_command_distinguishes_read_only_subcommands() {
        let dep_list = Cli::parse_from(["br", "dep", "list", "bd-123"]).command;
        let dep_add = Cli::parse_from(["br", "dep", "add", "bd-123", "bd-456"]).command;
        let label_list = Cli::parse_from(["br", "label", "list"]).command;
        let label_add = Cli::parse_from(["br", "label", "add", "bd-123", "--label", "ops"]).command;
        let comments_list = Cli::parse_from(["br", "comments", "bd-123"]).command;
        let comments_add = Cli::parse_from(["br", "comments", "add", "bd-123", "hello"]).command;
        let orphans = Cli::parse_from(["br", "orphans"]).command;
        let orphans_fix = Cli::parse_from(["br", "orphans", "--fix"]).command;

        assert!(!is_mutating_command(&dep_list));
        assert!(is_mutating_command(&dep_add));
        assert!(!is_mutating_command(&label_list));
        assert!(is_mutating_command(&label_add));
        assert!(!is_mutating_command(&comments_list));
        assert!(is_mutating_command(&comments_add));
        assert!(!is_mutating_command(&orphans));
        assert!(is_mutating_command(&orphans_fix));
    }

    #[test]
    fn comment_modifications_use_writer_authority_and_mutating_startup() {
        for args in [
            vec!["br", "comments", "edit", "bd-123", "7", "replacement"],
            vec!["br", "comments", "redact", "bd-123", "7"],
            vec!["br", "comments", "delete", "bd-123", "7", "--force"],
        ] {
            let cli = Cli::parse_from(args);
            assert!(is_mutating_command(&cli.command));
            assert!(needs_write_lock(&cli.command));
            assert!(!requires_read_only_storage(&cli.command));
            assert!(!build_cli_overrides(&cli).read_only_fast_open);
        }
    }

    #[test]
    fn sync_is_not_auto_imported_or_auto_flushed() {
        let sync_cmd = Cli::parse_from(["br", "sync"]).command;
        assert!(!is_mutating_command(&sync_cmd));
        assert!(!should_auto_import(&sync_cmd));
    }

    #[test]
    fn doctor_unblock_preview_and_apply_have_distinct_authority() {
        for argv in [
            vec!["br", "doctor", "unblock"],
            vec!["br", "doctor", "unblock", "--dry-run"],
        ] {
            let command = Cli::parse_from(argv).command;
            assert!(requires_read_only_storage(&command));
            assert!(!needs_write_lock(&command));
            assert!(!should_auto_import(&command));
            assert!(!is_mutating_command(&command));
            assert!(!command_must_refuse_during_pending_merge(&command));
        }
        let command = Cli::parse_from([
            "br",
            "doctor",
            "unblock",
            "--apply",
            "--expect",
            "reviewed-token",
        ])
        .command;
        assert!(needs_write_lock(&command));
        assert!(!requires_read_only_storage(&command));
        assert!(command_must_refuse_during_pending_merge(&command));
        assert!(!should_auto_import(&command));
        // The dedicated handler reports its committed transaction and export
        // separately; startup must not perform an unrelated automatic sync.
        assert!(!is_mutating_command(&command));
        assert!(Cli::try_parse_from(["br", "doctor", "unblock", "--apply"]).is_err());
        assert!(
            Cli::try_parse_from([
                "br",
                "doctor",
                "unblock",
                "--apply",
                "--expect",
                "token",
                "--dry-run",
            ])
            .is_err()
        );
    }

    #[test]
    fn coordination_reclaim_uses_mutation_authority_not_read_only_fallbacks() {
        let status = Cli::parse_from(["br", "coordination", "status"]).command;
        let reclaim = Cli::parse_from([
            "br",
            "coordination",
            "reclaim",
            "bd-123",
            "--expected-assignee",
            "OldAgent",
            "--if-unchanged",
            "2026-11-04T01:00:00Z",
            "--reservations",
            "reservations.json",
            "--actor",
            "NewAgent",
        ])
        .command;
        assert!(!is_mutating_command(&status));
        assert!(supports_read_only_fast_open(&status));
        assert!(is_mutating_command(&reclaim));
        assert!(needs_write_lock(&reclaim));
        assert!(should_auto_import(&reclaim));
        assert!(command_must_refuse_during_pending_merge(&reclaim));
        assert!(!requires_read_only_storage(&reclaim));
        assert!(!supports_read_only_fast_open(&reclaim));
        assert!(!supports_stale_jsonl_fallback(&reclaim));
        assert!(!supports_auto_import_read_only_probe(&reclaim));
    }

    #[test]
    fn pending_merge_guard_allows_only_merge_resume_among_sync_mutations() {
        let merge = Cli::parse_from(["br", "sync", "--merge"]).command;
        let force_db = Cli::parse_from(["br", "sync", "--merge", "--force-db"]).command;
        let force_jsonl = Cli::parse_from(["br", "sync", "--merge", "--force-jsonl"]).command;
        for command in [&merge, &force_db, &force_jsonl] {
            assert!(command_is_sync_merge(command));
            assert!(
                !command_must_refuse_during_pending_merge(command),
                "dedicated merge resume must remain available: {command:?}"
            );
            assert_eq!(
                pending_merge_startup_disposition(command),
                PendingMergeStartupDisposition::Resume
            );
        }

        let mutations = vec![
            Cli::parse_from(["br", "sync", "--flush-only"]).command,
            Cli::parse_from(["br", "sync", "--import-only"]).command,
            Cli::parse_from(["br", "sync", "--reconcile"]).command,
            Cli::parse_from(["br", "sync", "--reconcile-additive", "--apply"]).command,
        ];
        for command in &mutations {
            assert!(!command_is_sync_merge(command), "{command:?}");
            assert!(
                command_must_refuse_during_pending_merge(command),
                "non-merge sync mutation must fail closed: {command:?}"
            );
            assert_eq!(
                pending_merge_startup_disposition(command),
                PendingMergeStartupDisposition::Refuse
            );
        }
    }

    #[test]
    fn pending_merge_guard_covers_every_non_sync_mutation_family() {
        let mutations = vec![
            Cli::parse_from(["br", "create", "fixture"]).command,
            Cli::parse_from(["br", "update", "bd-one", "--title", "changed"]).command,
            Cli::parse_from(["br", "delete", "bd-one"]).command,
            Cli::parse_from(["br", "dep", "add", "bd-one", "bd-two"]).command,
            Cli::parse_from(["br", "label", "add", "bd-one", "--label", "p0"]).command,
            Cli::parse_from([
                "br",
                "gate",
                "report",
                "bd-one",
                "--gate",
                "ci",
                "--provider",
                "test",
                "--status",
                "pass",
            ])
            .command,
            Cli::parse_from([
                "br",
                "capacity",
                "exempt",
                "bd-one",
                "--status",
                "blocked",
                "--provider",
                "operator",
                "--reason",
                "pending merge guard fixture",
            ])
            .command,
            Cli::parse_from([
                "br",
                "capacity",
                "renew",
                "bd-one",
                "--status",
                "blocked",
                "--provider",
                "operator",
            ])
            .command,
            Cli::parse_from([
                "br",
                "capacity",
                "revoke",
                "bd-one",
                "--status",
                "blocked",
                "--provider",
                "operator",
            ])
            .command,
            Cli::parse_from(["br", "query", "save", "mine"]).command,
            Cli::parse_from(["br", "config", "set", "sync.auto_flush=true"]).command,
            Cli::parse_from(["br", "config", "edit"]).command,
            Cli::parse_from(["br", "history", "restore", "fixture.jsonl", "--force"]).command,
            Cli::parse_from(["br", "audit", "record", "--kind", "tool_call"]).command,
            Cli::parse_from(["br", "doctor", "--repair"]).command,
            Cli::parse_from(["br", "doctor", "--repair-indexes"]).command,
            Cli::parse_from(["br", "doctor", "undo", "latest"]).command,
            Cli::parse_from(["br", "agents", "--add", "--force"]).command,
        ];

        for command in &mutations {
            assert!(
                command_must_refuse_during_pending_merge(command),
                "pending receipt must refuse mutation before command execution: {command:?}"
            );
            assert_eq!(
                pending_merge_startup_disposition(command),
                PendingMergeStartupDisposition::Refuse
            );
        }
    }

    #[test]
    fn pending_merge_guard_preserves_read_only_commands() {
        let read_only = vec![
            Cli::parse_from(["br", "list"]).command,
            Cli::parse_from(["br", "show", "bd-one"]).command,
            Cli::parse_from(["br", "sync", "--status"]).command,
            Cli::parse_from(["br", "sync", "--witness"]).command,
            Cli::parse_from(["br", "sync", "--reconcile", "--dry-run"]).command,
            Cli::parse_from(["br", "sync", "--reconcile-additive"]).command,
            Cli::parse_from(["br", "gate", "list", "bd-one"]).command,
            Cli::parse_from(["br", "capacity", "exemptions", "bd-one"]).command,
            Cli::parse_from(["br", "query", "list"]).command,
            Cli::parse_from(["br", "config", "list"]).command,
            Cli::parse_from(["br", "history", "list"]).command,
            Cli::parse_from(["br", "audit", "summary"]).command,
            Cli::parse_from(["br", "doctor", "--repair", "--dry-run"]).command,
            Cli::parse_from(["br", "doctor", "undo", "latest", "--dry-run"]).command,
            Cli::parse_from(["br", "agents", "--add", "--dry-run"]).command,
        ];

        for command in &read_only {
            assert!(
                !command_must_refuse_during_pending_merge(command),
                "read-only command must remain usable: {command:?}"
            );
            assert_eq!(
                pending_merge_startup_disposition(command),
                PendingMergeStartupDisposition::ReadOnlyNoAutoSync,
                "read-only command must disable automatic import/export while pending"
            );
        }
    }

    /// One invocation of every command path `BR_READ_ONLY` admits. A command
    /// newly admitted in `permitted_in_read_only_mode` gets a sample here, and
    /// its arguments then have to be reviewed in `READ_ONLY_REVIEWED_ARGUMENTS`.
    const READ_ONLY_ADMITTED_SAMPLES: &[&[&str]] = &[
        &["br", "list"],
        &["br", "show", "bd-one"],
        &["br", "ready"],
        &["br", "search", "needle"],
        &["br", "scheduler"],
        &["br", "blocked"],
        &["br", "count"],
        &["br", "stale"],
        &["br", "lint"],
        &["br", "changelog"],
        &["br", "stats"],
        &["br", "status"],
        &["br", "graph", "--all"],
        &["br", "coordination", "status"],
        &["br", "dep", "list", "bd-one"],
        &["br", "dep", "tree", "bd-one"],
        &["br", "dep", "cycles"],
        &["br", "comments", "bd-one"],
        &["br", "comments", "list", "bd-one"],
        &["br", "label", "list"],
        &["br", "label", "list-all"],
        &["br", "query", "list"],
        &["br", "query", "run", "mine"],
        &["br", "epic", "status"],
        &["br", "orphans"],
        &["br", "sync", "--status"],
        &["br", "sync", "--witness"],
        &["br", "sync", "--check"],
        &["br", "sync", "--check", "HEAD"],
        &["br", "sync", "--reconcile", "--dry-run"],
        &["br", "config", "list"],
        &["br", "config", "get", "issue_prefix"],
        &["br", "config", "path"],
        &["br", "config", "schema"],
        &["br", "gate", "list", "bd-one"],
        &["br", "capacity", "exemptions"],
        &["br", "audit", "log", "bd-one"],
        &["br", "audit", "summary"],
        &["br", "info"],
        &["br", "where"],
        &["br", "doctor"],
        &["br", "doctor", "--repair", "--dry-run"],
        &["br", "doctor", "capabilities"],
        &["br", "doctor", "robot-docs"],
        &["br", "doctor", "health"],
        &["br", "doctor", "ls"],
        &["br", "doctor", "explain", "--list"],
        &["br", "doctor", "undo", "latest", "--dry-run"],
        &["br", "doctor", "unblock", "bd-one"],
        &["br", "doctor", "migrate-schema", "plan"],
        &["br", "doctor", "migrate-schema", "heal", "--dry-run"],
        &[
            "br",
            "doctor",
            "migrate-schema",
            "undo",
            "latest",
            "--dry-run",
        ],
        &["br", "create", "fixture", "--dry-run"],
        &["br", "delete", "bd-one", "--dry-run"],
        &["br", "epic", "close-eligible", "--dry-run"],
        &["br", "version"],
        &["br", "schema"],
        &["br", "capabilities"],
        &["br", "robot-docs", "guide"],
        &["br", "completions", "bash"],
    ];

    /// Every argument of every command path `BR_READ_ONLY` admits, each one
    /// reviewed for whether it can write. `""` is the top level, whose
    /// arguments (the global ones included) reach every command.
    ///
    /// The admission check works per command, so an argument added later to
    /// an admitted command would be admitted without anyone deciding to (as
    /// `doctor --bundle` and `doctor --selftest` once were). When
    /// `read_only_admitted_commands_accept_only_reviewed_arguments` fails
    /// because a command gained an argument, decide whether that argument can
    /// write anything: the database, JSONL, the workspace, or any other file.
    /// If it can, make `permitted_in_read_only_mode` refuse it, like
    /// `completions --output`, and add a refused case to
    /// `read_only_env_admits_reads_and_refuses_every_mutation_family`. Either
    /// way, then add it here.
    const READ_ONLY_REVIEWED_ARGUMENTS: &[(&str, &[&str])] = &[
        (
            "",
            &[
                "--actor",
                "--allow-stale",
                "--db",
                "--json",
                "--lock-timeout",
                "--no-auto-flush",
                "--no-auto-import",
                "--no-color",
                "--no-daemon",
                "--no-db",
                "--quiet",
                "--verbose",
            ],
        ),
        ("audit log", &["--since", "<id>"]),
        ("audit summary", &["--days"]),
        (
            "blocked",
            &[
                "--detailed",
                "--format",
                "--label",
                "--limit",
                "--priority",
                "--robot",
                "--stats",
                "--type",
                "--wrap",
            ],
        ),
        ("capabilities", &["--command", "--format", "--stats"]),
        ("capacity exemptions", &["--history", "--robot", "<id>"]),
        (
            "changelog",
            &["--robot", "--since", "--since-commit", "--since-tag"],
        ),
        ("comments", &["--include-deleted", "--wrap", "<id>"]),
        ("comments list", &["--include-deleted", "--wrap", "<id>"]),
        ("completions", &["--output", "<shell>"]),
        ("config get", &["<key>"]),
        ("config list", &["--project", "--user"]),
        ("config path", &[]),
        ("config schema", &["--format"]),
        (
            "coordination status",
            &[
                "--agents",
                "--comments",
                "--format",
                "--owner-kind",
                "--reservations",
                "--robot",
                "--stats",
            ],
        ),
        (
            "count",
            &[
                "--assignee",
                "--by",
                "--by-assignee",
                "--by-label",
                "--by-priority",
                "--by-status",
                "--by-type",
                "--exclude-label",
                "--include-closed",
                "--include-templates",
                "--priority",
                "--status",
                "--title-contains",
                "--type",
                "--unassigned",
            ],
        ),
        (
            "create",
            &[
                "--acceptance-criteria",
                "--agent-context",
                "--agent-name",
                "--assignee",
                "--defer",
                "--deps",
                "--description",
                "--description-file",
                "--dry-run",
                "--due",
                "--ephemeral",
                "--estimate",
                "--external-ref",
                "--file",
                "--harness",
                "--labels",
                "--model",
                "--owner",
                "--parent",
                "--prerequisites",
                "--priority",
                "--silent",
                "--slug",
                "--status",
                "--title",
                "--type",
                "<title>",
            ],
        ),
        (
            "delete",
            &[
                "--cascade",
                "--dry-run",
                "--force",
                "--from-file",
                "--hard",
                "--reason",
                "<ids>",
            ],
        ),
        ("dep cycles", &["--blocking-only", "--include-closed"]),
        (
            "dep list",
            &["--direction", "--format", "--stats", "--type", "<issue>"],
        ),
        (
            "dep tree",
            &["--direction", "--format", "--max-depth", "<issue>"],
        ),
        (
            "doctor",
            &[
                "--allow-repeated-repair",
                "--bundle",
                "--bundle-events",
                "--dry-run",
                "--git-runtime-files",
                "--include-db",
                "--include-jsonl",
                "--keep",
                "--only",
                "--quick",
                "--repair",
                "--repair-indexes",
                "--robot-triage",
                "--selftest",
                "--selftest-dir",
                "--skip",
                "--unsafe-auto-fix",
            ],
        ),
        ("doctor capabilities", &["--command", "--format"]),
        ("doctor explain", &["--json", "--list", "<finding_id>"]),
        ("doctor health", &["--json"]),
        ("doctor ls", &["--json"]),
        (
            "doctor migrate-schema heal",
            &["--discard-db-only", "--dry-run", "--json"],
        ),
        ("doctor migrate-schema plan", &["--json"]),
        (
            "doctor migrate-schema undo",
            &["--dry-run", "--json", "<run_id>"],
        ),
        ("doctor robot-docs", &["--format"]),
        (
            "doctor unblock",
            &[
                "--agent-name",
                "--apply",
                "--authorize",
                "--dry-run",
                "--expect",
                "--harness",
                "--model",
                "--to-status",
                "<ids>",
            ],
        ),
        ("doctor undo", &["--dry-run", "--json", "<run_id>"]),
        (
            "epic close-eligible",
            &["--dry-run", "--transition-comment"],
        ),
        ("epic status", &["--eligible-only"]),
        ("gate list", &["--robot", "<id>"]),
        (
            "graph",
            &["--all", "--compact", "--dependencies", "--dot", "<issue>"],
        ),
        (
            "info",
            &["--projections", "--schema", "--thanks", "--whats-new"],
        ),
        ("label list", &["<issue>"]),
        ("label list-all", &[]),
        ("lint", &["--status", "--type", "<ids>"]),
        (
            "list",
            &[
                "--all",
                "--assignee",
                "--deferred",
                "--desc-contains",
                "--exclude-label",
                "--fields",
                "--format",
                "--id",
                "--label",
                "--label-any",
                "--limit",
                "--long",
                "--notes-contains",
                "--offset",
                "--overdue",
                "--pretty",
                "--priority",
                "--priority-max",
                "--priority-min",
                "--reverse",
                "--sort",
                "--stats",
                "--status",
                "--title-contains",
                "--tree",
                "--type",
                "--unassigned",
                "--wrap",
            ],
        ),
        ("orphans", &["--details", "--fix", "--robot"]),
        ("query list", &[]),
        (
            "query run",
            &[
                "--all",
                "--assignee",
                "--deferred",
                "--desc-contains",
                "--exclude-label",
                "--fields",
                "--format",
                "--id",
                "--label",
                "--label-any",
                "--limit",
                "--long",
                "--notes-contains",
                "--offset",
                "--overdue",
                "--pretty",
                "--priority",
                "--priority-max",
                "--priority-min",
                "--reverse",
                "--sort",
                "--stats",
                "--status",
                "--title-contains",
                "--tree",
                "--type",
                "--unassigned",
                "--wrap",
                "<name>",
            ],
        ),
        (
            "ready",
            &[
                "--assignee",
                "--brief",
                "--epic",
                "--exclude-label",
                "--format",
                "--include-deferred",
                "--label",
                "--label-any",
                "--limit",
                "--parent",
                "--priority",
                "--recursive",
                "--robot",
                "--sort",
                "--stats",
                "--type",
                "--unassigned",
                "--wrap",
            ],
        ),
        ("robot-docs guide", &["--format", "--stats"]),
        (
            "scheduler",
            &[
                "--candidate-limit",
                "--format",
                "--limit",
                "--robot",
                "--stale-claim-hours",
                "--stats",
            ],
        ),
        ("schema", &["--format", "--stats", "<target>"]),
        (
            "search",
            &[
                "--all",
                "--assignee",
                "--deferred",
                "--desc-contains",
                "--exclude-label",
                "--fields",
                "--format",
                "--id",
                "--label",
                "--label-any",
                "--limit",
                "--long",
                "--notes-contains",
                "--offset",
                "--overdue",
                "--pretty",
                "--priority",
                "--priority-max",
                "--priority-min",
                "--reverse",
                "--sort",
                "--stats",
                "--status",
                "--title-contains",
                "--tree",
                "--type",
                "--unassigned",
                "--wrap",
                "<query>",
            ],
        ),
        (
            "show",
            &["--format", "--no-wrap", "--stats", "--wrap", "<ids>"],
        ),
        ("stale", &["--days", "--status"]),
        (
            "stats",
            &[
                "--activity",
                "--activity-hours",
                "--by-assignee",
                "--by-label",
                "--by-priority",
                "--by-type",
                "--format",
                "--no-activity",
                "--robot",
                "--stats",
            ],
        ),
        (
            "status",
            &[
                "--activity",
                "--activity-hours",
                "--by-assignee",
                "--by-label",
                "--by-priority",
                "--by-type",
                "--format",
                "--no-activity",
                "--robot",
                "--stats",
            ],
        ),
        (
            "sync",
            &[
                "--allow-external-jsonl",
                "--apply",
                "--base",
                // Reads the issue/history export pair from the work tree, the
                // Git index or a revision (rev-parse, ls-files, ls-tree,
                // cat-file only); admitted alone like --witness.
                "--check",
                "--dry-run",
                "--error-policy",
                "--expect-plan-sha256",
                "--export-parallelism",
                "--flush-only",
                "--force",
                "--force-db",
                "--force-jsonl",
                "--import-only",
                "--manifest",
                "--merge",
                "--migrate-source-repo-path",
                "--orphans",
                "--rebuild",
                "--reconcile",
                "--reconcile-additive",
                "--rename-prefix",
                "--resolve-source-id",
                "--robot",
                "--skip-invalid-records",
                // Writes blobs and the Git index; refused in any combination.
                "--stage",
                "--status",
                "--witness",
                "--witness-chunk-lines",
                "--witness-parallelism",
            ],
        ),
        ("version", &["--check", "--short"]),
        ("where", &[]),
    ];

    /// The subcommand path a sample invocation selects, such as `"dep tree"`.
    fn read_only_command_path(args: &[&str]) -> std::result::Result<String, String> {
        let matches = Cli::command()
            .try_get_matches_from(args)
            .map_err(|error| format!("{args:?} must parse: {error}"))?;
        let mut path = Vec::new();
        let mut current = &matches;
        while let Some((name, sub)) = current.subcommand() {
            path.push(name.to_string());
            current = sub;
        }
        Ok(path.join(" "))
    }

    /// Every argument a command defines, by the spelling a user types:
    /// `--long`, `-s` when there is no long form, or `<id>` for a positional.
    fn read_only_argument_spellings(command: &clap::Command) -> Vec<String> {
        let mut spellings: Vec<String> = command
            .get_arguments()
            .map(|arg| match (arg.get_long(), arg.get_short()) {
                (Some(long), _) => format!("--{long}"),
                (None, Some(short)) => format!("-{short}"),
                (None, None) => format!("<{}>", arg.get_id()),
            })
            .collect();
        spellings.sort();
        spellings
    }

    /// Fails when an admitted command gains, loses or renames an argument, or
    /// when a command is admitted without its arguments being reviewed. See
    /// `READ_ONLY_REVIEWED_ARGUMENTS` for what to do when it fails.
    #[test]
    fn read_only_admitted_commands_accept_only_reviewed_arguments() {
        let root = Cli::command();
        let mut problems = Vec::new();
        let mut paths = std::collections::BTreeSet::from([String::new()]);
        for args in READ_ONLY_ADMITTED_SAMPLES {
            match read_only_command_path(args) {
                Ok(path) => {
                    paths.insert(path);
                }
                Err(problem) => problems.push(problem),
            }
        }

        let reviewed: std::collections::BTreeMap<&str, &[&str]> =
            READ_ONLY_REVIEWED_ARGUMENTS.iter().copied().collect();
        let mut current_table = String::new();
        for path in &paths {
            let mut command = &root;
            for name in path.split_whitespace() {
                command = command
                    .find_subcommand(name)
                    .unwrap_or_else(|| panic!("parsed path {path:?} has no {name:?}"));
            }
            let spellings = read_only_argument_spellings(command);
            let quoted: Vec<String> = spellings.iter().map(|s| format!("{s:?}")).collect();
            current_table.push_str(&format!("        ({path:?}, &[{}]),\n", quoted.join(", ")));
            match reviewed.get(path.as_str()) {
                Some(pinned)
                    if pinned
                        .iter()
                        .copied()
                        .eq(spellings.iter().map(String::as_str)) => {}
                Some(pinned) => problems.push(format!(
                    "{path:?}: reviewed {pinned:?}, but the command now accepts {spellings:?}"
                )),
                None => problems.push(format!(
                    "{path:?}: admitted, but its arguments were never reviewed"
                )),
            }
        }
        for path in reviewed.keys() {
            if !paths.contains(*path) {
                problems.push(format!(
                    "{path:?}: reviewed, but no admitted sample reaches it any more"
                ));
            }
        }
        assert!(
            problems.is_empty(),
            "BR_READ_ONLY argument review is out of date:\n{}\n\nCurrent arguments of every admitted \
             command path (review each new one before pasting into READ_ONLY_REVIEWED_ARGUMENTS):\n{current_table}",
            problems.join("\n")
        );
    }

    /// GitHub #615: `BR_READ_ONLY` admits reads, previews and workspace-free
    /// commands, and refuses every mutation family, before startup.
    #[test]
    fn read_only_env_admits_reads_and_refuses_every_mutation_family() {
        for args in READ_ONLY_ADMITTED_SAMPLES {
            let command = Cli::try_parse_from(*args)
                .unwrap_or_else(|error| panic!("{args:?} must parse: {error}"))
                .command;
            assert!(permitted_in_read_only_mode(&command), "{args:?}");
            assert!(refuse_outside_read_only_mode(&command).is_ok(), "{args:?}");
        }

        let refused: Vec<&[&str]> = vec![
            &["br", "init"],
            &["br", "create", "fixture"],
            &["br", "update", "bd-one", "--title", "changed"],
            &["br", "close", "bd-one"],
            &["br", "reopen", "bd-one"],
            &["br", "delete", "bd-one"],
            &["br", "dep", "add", "bd-one", "bd-two"],
            &["br", "label", "add", "bd-one", "--label", "p0"],
            &["br", "comments", "add", "bd-one", "hello"],
            &["br", "query", "save", "mine"],
            &["br", "orphans", "--fix"],
            &["br", "epic", "close-eligible"],
            &["br", "sync", "--flush-only"],
            &["br", "sync", "--import-only"],
            &["br", "sync", "--merge"],
            &["br", "sync", "--reconcile"],
            &["br", "sync", "--reconcile-additive", "--apply"],
            &["br", "config", "set", "sync.auto_flush=true"],
            &["br", "config", "edit"],
            &["br", "history", "restore", "fixture.jsonl", "--force"],
            &["br", "audit", "record", "--kind", "tool_call"],
            &["br", "doctor", "--repair"],
            &["br", "doctor", "--repair-indexes"],
            &["br", "doctor", "undo", "latest"],
            &["br", "agents", "--add", "--force"],
            &["br", "completions", "bash", "--output", "completions.bash"],
            &["br", "sync", "--witness", "--flush-only"],
            &["br", "sync", "--stage", "bd-one"],
            &["br", "sync", "--check", "--stage", "bd-one"],
            &["br", "sync", "--check", "--flush-only"],
            &["br", "doctor", "--selftest"],
            &["br", "doctor", "--bundle", "doctor.tar.gz"],
            &[
                "br",
                "doctor",
                "unblock",
                "bd-one",
                "--apply",
                "--expect",
                "plan-token",
            ],
            &["br", "doctor", "migrate-schema", "heal"],
            &["br", "doctor", "migrate-schema", "undo", "latest"],
        ];
        for args in refused {
            let command = Cli::try_parse_from(args)
                .unwrap_or_else(|error| panic!("{args:?} must parse: {error}"))
                .command;
            assert!(!permitted_in_read_only_mode(&command), "{args:?}");
            let error = refuse_outside_read_only_mode(&command).expect_err("refused");
            assert!(
                matches!(&error, BeadsError::ValidationWithHint { field, .. } if field == READ_ONLY_ENV),
                "{args:?}: {error:?}"
            );
        }
        // `serve` starts like a read, but the MCP tools it serves write.
        #[cfg(feature = "mcp")]
        assert!(!permitted_in_read_only_mode(
            &Cli::parse_from(["br", "serve"]).command
        ));
        #[cfg(feature = "self_update")]
        assert!(!permitted_in_read_only_mode(
            &Cli::parse_from(["br", "upgrade"]).command
        ));
    }

    #[test]
    fn read_only_env_value_fails_closed() {
        for value in ["1", "true", "TRUE", "yes", "on", "enabled", "y"] {
            assert!(read_only_env_value_enables(OsStr::new(value)), "{value}");
        }
        for value in ["", " ", "0", "false", "No", "OFF"] {
            assert!(!read_only_env_value_enables(OsStr::new(value)), "{value:?}");
        }
    }

    #[test]
    fn no_db_sync_write_intent_covers_jsonl_rewriters_only() {
        let flush = Cli::parse_from(["br", "sync", "--flush-only"]).command;
        let merge = Cli::parse_from(["br", "sync", "--merge"]).command;
        let force_merge = Cli::parse_from(["br", "sync", "--merge", "--force-jsonl"]).command;
        let import = Cli::parse_from(["br", "sync", "--import-only"]).command;
        let status = Cli::parse_from(["br", "sync", "--status"]).command;
        let witness = Cli::parse_from(["br", "sync", "--witness"]).command;
        let additive_plan = Cli::parse_from(["br", "sync", "--reconcile-additive"]).command;

        assert!(no_db_jsonl_write_intent(&flush));
        assert!(no_db_jsonl_write_intent(&merge));
        assert!(no_db_jsonl_write_intent(&force_merge));
        assert!(!no_db_jsonl_write_intent(&import));
        assert!(!no_db_jsonl_write_intent(&status));
        assert!(!no_db_jsonl_write_intent(&witness));
        assert!(!no_db_jsonl_write_intent(&additive_plan));
    }

    #[test]
    fn sync_modes_require_write_lock_before_storage_open() {
        // Regression: `br sync --flush-only` calls `finalize_export` inside a
        // `with_write_transaction` (clears dirty flags, updates
        // jsonl_content_hash + last_export_time + needs_flush metadata, writes
        // export hashes). That makes it a write-side operation as far as
        // fsqlite is concerned. Previously the `needs_write_lock` match arm
        // excluded `--flush-only`, leaving two concurrent `br sync
        // --flush-only` invocations — or one racing a mutating command's
        // auto-flush — to hit the fsqlite concurrent-write deadlock that the
        // `.write.lock` was specifically introduced (issue #243) to prevent.
        //
        // `br sync --status` is read-only after storage is open, but the open
        // path can apply runtime metadata defaults, recover from JSONL, or move
        // sidecars. It must therefore serialize before entering `sync::execute`.
        let flush_only = Cli::parse_from(["br", "sync", "--flush-only"]).command;
        let status = Cli::parse_from(["br", "sync", "--status"]).command;
        let witness = Cli::parse_from(["br", "sync", "--witness"]).command;
        let merge = Cli::parse_from(["br", "sync", "--merge"]).command;
        let import_only = Cli::parse_from(["br", "sync", "--import-only"]).command;
        let reconcile_plan = Cli::parse_from(["br", "sync", "--reconcile-additive"]).command;
        let reconcile_apply =
            Cli::parse_from(["br", "sync", "--reconcile-additive", "--apply"]).command;
        let default_sync = Cli::parse_from(["br", "sync"]).command;

        assert!(
            needs_write_lock(&flush_only),
            "`br sync --flush-only` writes DB metadata and must serialize via .write.lock"
        );
        assert!(
            needs_write_lock(&status),
            "`br sync --status` opens storage and must serialize before recovery/schema work"
        );
        assert!(
            !needs_write_lock(&witness),
            "`br sync --witness` reads JSONL without opening SQLite and should not wait on .write.lock"
        );
        assert!(needs_write_lock(&merge));
        assert!(needs_write_lock(&import_only));
        assert!(
            !needs_write_lock(&reconcile_plan),
            "additive dry-run opens the current database read-only and must not acquire the writer lock"
        );
        assert!(
            !needs_write_lock(&reconcile_apply),
            "additive apply owns redirect-aware resolution and its exact terminal workspace lock inside the hardened reviewed-apply wrapper"
        );
        assert!(
            !needs_write_lock(&default_sync),
            "bare `br sync` fails validation before storage open and should not wait on .write.lock"
        );
    }

    #[test]
    fn doctor_requires_write_lock_only_for_explicit_mutations() {
        let inspect = Cli::parse_from(["br", "doctor"]).command;
        let repair = Cli::parse_from(["br", "doctor", "--repair"]).command;
        let repair_indexes = Cli::parse_from(["br", "doctor", "--repair-indexes"]).command;
        let capabilities =
            Cli::parse_from(["br", "doctor", "capabilities", "--format", "json"]).command;
        let robot_docs =
            Cli::parse_from(["br", "doctor", "robot-docs", "--format", "json"]).command;
        let health = Cli::parse_from(["br", "doctor", "health", "--json"]).command;
        let ls = Cli::parse_from(["br", "doctor", "ls", "--json"]).command;
        let explain =
            Cli::parse_from(["br", "doctor", "explain", "permissions.write_lock"]).command;
        let undo = Cli::parse_from(["br", "doctor", "undo", "latest"]).command;

        assert!(
            !needs_write_lock(&inspect),
            "`br doctor` inspects verified private copies without creating source locks"
        );
        assert!(needs_write_lock(&repair));
        assert!(needs_write_lock(&repair_indexes));
        assert!(needs_write_lock(&undo));
        assert!(
            !needs_write_lock(&capabilities),
            "capabilities is a pure contract surface and must not depend on workspace lock health"
        );
        assert!(
            !needs_write_lock(&robot_docs),
            "robot-docs is a pure help surface and must not depend on workspace lock health"
        );
        assert!(
            !needs_write_lock(&health),
            "health is read-only filesystem liveness and must not acquire the DB write lock"
        );
        assert!(
            !needs_write_lock(&ls),
            "ls only reads .doctor/runs and must not acquire the DB write lock"
        );
        assert!(
            !needs_write_lock(&explain),
            "explain is a read-only diagnostic surface and must not acquire the DB write lock"
        );
        for args in [
            vec!["br", "doctor", "--robot-triage"],
            vec!["br", "doctor", "--repair", "--dry-run"],
            vec!["br", "doctor", "--repair-indexes", "--dry-run"],
            vec!["br", "doctor", "undo", "latest", "--dry-run"],
            vec!["br", "doctor", "migrate-schema", "plan"],
            vec!["br", "doctor", "migrate-schema", "heal", "--dry-run"],
            vec!["br", "doctor", "migrate-schema", "undo", "run", "--dry-run"],
        ] {
            let cli = Cli::parse_from(args);
            assert!(!needs_write_lock(&cli.command), "{:?}", cli.command);
            assert!(
                requires_read_only_storage(&cli.command),
                "{:?}",
                cli.command
            );
            assert_eq!(
                pending_merge_startup_disposition(&cli.command),
                PendingMergeStartupDisposition::ReadOnlyNoAutoSync,
                "a preview must not join the pending-merge mutation gate: {:?}",
                cli.command,
            );
        }
    }

    #[test]
    fn diagnostic_and_config_commands_skip_auto_import() {
        let cases: &[&[&str]] = &[
            &["br", "doctor"],
            &["br", "capabilities"],
            &["br", "robot-docs", "guide"],
            &["br", "where"],
            &["br", "schema"],
            &["br", "config", "path"],
            &["br", "history", "list"],
            &["br", "orphans"],
        ];

        for argv in cases {
            let command = Cli::parse_from(*argv).command;
            assert!(
                !should_auto_import(&command),
                "command should not auto-import: {command:?}"
            );
        }
    }

    #[test]
    fn orphans_defers_auto_import_but_keeps_write_lock_when_initialized() {
        let command = Cli::parse_from(["br", "orphans"]).command;
        assert!(!should_auto_import(&command));
        assert!(needs_write_lock(&command));
    }

    #[test]
    fn orphans_fix_uses_mutating_flush_pipeline_without_startup_auto_import() {
        let command = Cli::parse_from(["br", "orphans", "--fix"]).command;
        assert!(is_mutating_command(&command));
        assert!(!should_auto_import(&command));
        assert!(needs_write_lock(&command));
    }

    #[test]
    fn direct_storage_inspection_commands_require_write_lock() {
        let cases: &[&[&str]] = &[
            &["br", "list"],
            &["br", "audit", "summary"],
            &["br", "config", "list"],
            &["br", "info"],
            &["br", "where"],
        ];

        for argv in cases {
            let command = Cli::parse_from(*argv).command;
            assert!(
                needs_write_lock(&command),
                "storage-opening command should serialize DB-family access: {command:?}"
            );
        }
    }

    #[test]
    fn config_path_and_edit_do_not_require_db_write_lock() {
        let cases: &[&[&str]] = &[
            &["br", "config", "path"],
            &["br", "config", "edit"],
            &["br", "capabilities"],
            &["br", "robot-docs", "guide"],
        ];

        for argv in cases {
            let command = Cli::parse_from(*argv).command;
            assert!(
                !needs_write_lock(&command),
                "config command should not lock when it does not inspect the DB: {command:?}"
            );
        }
    }

    #[test]
    fn auto_import_expected_prefix_uses_merged_config_layers() {
        let temp = TempDir::new().expect("tempdir");
        let beads_dir = temp.path().join(".beads");
        fs::create_dir_all(&beads_dir).expect("create beads dir");
        fs::write(
            beads_dir.join("config.yaml"),
            "issue_prefix: document-intelligence\n",
        )
        .expect("write config");

        let mut storage_result =
            config::open_storage_with_cli(&beads_dir, &config::CliOverrides::default())
                .expect("open storage");
        storage_result
            .storage
            .set_config("issue_prefix", "db-prefix")
            .expect("set db prefix");

        let prefix =
            resolve_auto_import_expected_prefix(&storage_result, &config::CliOverrides::default())
                .expect("resolve prefix");

        assert_eq!(prefix, "document-intelligence");
    }

    #[test]
    fn preopened_storage_reuses_startup_paths() {
        let temp = TempDir::new().expect("tempdir");
        let beads_dir = temp.path().join(".beads");
        fs::create_dir_all(&beads_dir).expect("create beads dir");

        let first_jsonl = beads_dir.join("first.jsonl");
        let second_jsonl = beads_dir.join("second.jsonl");
        let metadata_path = beads_dir.join("metadata.json");
        fs::write(
            &metadata_path,
            r#"{"database":"beads.db","jsonl_export":"first.jsonl"}"#,
        )
        .expect("write initial metadata");

        let mut overrides = config::CliOverrides::default();
        overrides.db = Some(beads_dir.join("beads.db"));
        overrides.no_db = Some(true);
        let mut ctx = StartupContext::init(&overrides).expect("startup context");

        fs::write(
            &metadata_path,
            r#"{"database":"beads.db","jsonl_export":"second.jsonl"}"#,
        )
        .expect("rewrite metadata");

        let storage_ctx = open_storage_from_ctx(&mut ctx, None).expect("preopened storage");

        assert_eq!(storage_ctx.paths.jsonl_path, first_jsonl);
        assert_ne!(storage_ctx.paths.jsonl_path, second_jsonl);
    }

    #[test]
    fn create_dispatch_reuses_preopened_storage_context() {
        let temp = TempDir::new().expect("tempdir");
        let beads_dir = temp.path().join(".beads");
        fs::create_dir_all(&beads_dir).expect("create beads dir");

        let first_db = beads_dir.join("first.db");
        let second_db = beads_dir.join("second.db");
        let metadata_path = beads_dir.join("metadata.json");
        fs::write(
            &metadata_path,
            format!(
                r#"{{"database":"{}","jsonl_export":"issues.jsonl"}}"#,
                first_db.display()
            ),
        )
        .expect("write initial metadata");

        let overrides = config::CliOverrides::default();
        let startup =
            config::load_startup_config_with_paths(&beads_dir, None).expect("startup context");

        fs::write(
            &metadata_path,
            format!(
                r#"{{"database":"{}","jsonl_export":"issues.jsonl"}}"#,
                second_db.display()
            ),
        )
        .expect("rewrite metadata");

        let cli = Cli::parse_from(["br", "--json", "create", "Use preopened storage"]);
        let output_ctx = OutputContext::from_args(&cli);
        let Commands::Create(args) = cli.command else {
            unreachable!("expected create command");
        };
        let mut storage_result = Some(
            config::open_storage_with_startup_config(startup, &overrides, false)
                .expect("preopened storage"),
        );

        execute_create_command(&args, &overrides, &output_ctx, &mut storage_result)
            .expect("create should use preopened storage");

        assert!(storage_result.is_none());

        let first_storage =
            beads_rust::storage::SqliteStorage::open(&first_db).expect("open first db");
        assert_eq!(first_storage.count_issues().expect("count first db"), 1);
        assert!(
            !second_db.exists(),
            "create dispatch reopened storage from rewritten metadata instead of using preopened context"
        );
    }

    #[test]
    fn should_render_errors_as_json_when_command_requests_json_format() {
        let cli = Cli::parse_from(["br", "list", "--format", "json"]);
        assert!(should_render_errors_as_json_with_env(&cli, None));
    }

    #[test]
    fn should_render_errors_as_json_for_query_run_json_format() {
        let cli = Cli::parse_from(["br", "query", "run", "saved", "--format", "json"]);
        assert!(should_render_errors_as_json_with_env(&cli, None));
    }

    #[test]
    fn should_render_errors_as_json_for_doctor_robot_triage() {
        let cli = Cli::parse_from(["br", "doctor", "--robot-triage"]);
        assert!(should_render_errors_as_json_with_env(&cli, None));
    }

    #[test]
    fn restores_default_sigpipe_for_text_output_commands() {
        for argv in [
            vec!["br", "list"],
            vec!["br", "ready"],
            vec!["br", "lint"],
            vec!["br", "list", "--format", "csv"],
            vec!["br", "update", "bd-one", "--priority", "2"],
            vec!["br", "--quiet", "list"],
        ] {
            let cli = Cli::parse_from(argv.clone());
            let structured = should_render_errors_as_json_with_env(&cli, None);
            assert!(
                !structured,
                "{argv:?} is a text-output command and must not be classified as structured"
            );
            assert!(
                should_restore_default_sigpipe(&cli, structured),
                "{argv:?} must die quietly by SIGPIPE like any Unix filter (#434)"
            );
        }
    }

    #[test]
    fn keeps_sigpipe_ignored_for_structured_output_commands() {
        for (argv, env_format) in [
            (vec!["br", "list", "--json"], None),
            (vec!["br", "--json", "list"], None),
            (vec!["br", "list", "--format", "json"], None),
            (vec!["br", "list", "--format", "toon"], None),
            (vec!["br", "ready", "--robot"], None),
            (vec!["br", "doctor", "--robot-triage"], None),
            (vec!["br", "list"], Some(OutputFormat::Json)),
            (vec!["br", "list"], Some(OutputFormat::Toon)),
        ] {
            let cli = Cli::parse_from(argv.clone());
            let structured = should_render_errors_as_json_with_env(&cli, env_format);
            assert!(
                structured,
                "{argv:?} with env {env_format:?} must be classified as structured output"
            );
            assert!(
                !should_restore_default_sigpipe(&cli, structured),
                "{argv:?} streams JSON/TOON and must keep the exit-0 broken-pipe contract"
            );
        }
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn keeps_sigpipe_ignored_for_the_mcp_server() {
        let cli = Cli::parse_from(["br", "serve"]);
        let structured = should_render_errors_as_json_with_env(&cli, None);
        assert!(
            !should_restore_default_sigpipe(&cli, structured),
            "br serve must see EPIPE as an error so the stdio transport can shut down cooperatively"
        );
    }

    #[test]
    fn should_render_errors_as_json_when_command_requests_toon_format() {
        let cli = Cli::parse_from(["br", "list", "--format", "toon"]);
        assert!(should_render_errors_as_json_with_env(&cli, None));
    }

    #[test]
    fn should_render_errors_as_json_when_env_requests_json_format() {
        let cli = Cli::parse_from(["br", "history", "list"]);
        assert!(should_render_errors_as_json_with_env(
            &cli,
            Some(OutputFormat::Json)
        ));
    }

    #[test]
    fn should_render_errors_as_json_when_env_requests_toon_format() {
        let cli = Cli::parse_from(["br", "history", "list"]);
        assert!(should_render_errors_as_json_with_env(
            &cli,
            Some(OutputFormat::Toon)
        ));
    }

    #[test]
    fn should_not_render_errors_as_json_without_json_request() {
        let cli = Cli::parse_from(["br", "history", "list"]);
        assert!(!should_render_errors_as_json_with_env(&cli, None));
    }

    #[test]
    fn preopen_storage_skips_commands_without_bootstrap_or_flush_work() {
        assert!(!should_preopen_storage(true, false));
    }

    #[test]
    fn preopen_storage_keeps_mutating_auto_flush_path() {
        assert!(should_preopen_storage(true, true));
    }

    #[test]
    fn preopen_storage_keeps_bootstrap_path_for_staleness_checks() {
        assert!(should_preopen_storage(true, true));
    }

    #[test]
    fn preopen_storage_requires_write_lock_before_open() {
        assert!(should_acquire_startup_write_lock(false, true, false));
        assert!(should_acquire_startup_write_lock(true, false, false));
        assert!(should_acquire_startup_write_lock(true, true, false));
        assert!(!should_acquire_startup_write_lock(false, false, false));
        assert!(!should_acquire_startup_write_lock(false, true, true));
        assert!(!should_acquire_startup_write_lock(true, false, true));
        assert!(!should_acquire_startup_write_lock(true, true, true));
    }
}
