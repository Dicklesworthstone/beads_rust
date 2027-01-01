//! Swarm coordination diagnostics and explicit, guarded ownership handoff.

use crate::cli::{
    CoordinationOwnerKindArg, CoordinationReclaimArgs, CoordinationStatusArgs, OutputFormat,
    UpdateArgs, resolve_output_format_basic_with_outer_mode,
};
use crate::config;
use crate::coordination::{
    AgentMailAgentSnapshot, AgentMailReservationSnapshot, ClaimAssessmentInput, ClaimOwnerKind,
    ClaimReclaimGuard, CoordinationClaimRow, CoordinationComment, CoordinationIssueRow,
    CoordinationStatusOutput, CoordinationWorkspaceCounts, ReclaimCommandContext,
    ReservationEvidence, ReservationEvidenceProvenance, advisory_for_claim, assess_claim,
    reclaim_allowed_by_policy, reclaim_audit_message, reservation_evidence_from_snapshots,
};
use crate::error::{BeadsError, Result};
use crate::format::{sanitize_terminal_inline, truncate_title};
use crate::model::{Comment, Issue, Status};
use crate::output::{OutputContext, OutputMode};
use crate::storage::{ListFilters, ReadyFilters, ReadySortPolicy, SqliteStorage};
use crate::util::id::{IdResolver, ResolverConfig};
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// Execute an explicit reclaim under the normal update/write/export machinery.
/// The supplied snapshots are reloaded, and storage repeats the ownership and
/// eligibility guards inside the audit-and-transfer transaction.
///
/// # Errors
///
/// Refuses missing actors, stale ownership revisions, unsafe evidence, and any
/// ordinary claim/workflow rejection without partially transferring ownership.
pub fn execute_reclaim_with_storage(
    args: &CoordinationReclaimArgs,
    cli: &config::CliOverrides,
    ctx: &OutputContext,
    pre_opened: &mut Option<config::OpenStorageResult>,
) -> Result<()> {
    let actor = cli
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            BeadsError::validation_with_hint(
                "actor",
                "coordination reclaim requires an explicit non-empty --actor",
                "Set AGENT_NAME to the reclaiming agent and pass --actor \"$AGENT_NAME\".",
            )
        })?;
    let expected_assignee = args.expected_assignee.trim();
    if expected_assignee.is_empty() || actor.eq_ignore_ascii_case(expected_assignee) {
        return Err(BeadsError::validation(
            "expected-assignee",
            "reclaim requires a non-empty previous assignee different from the new actor",
        ));
    }
    let expected_updated_at = super::update::parse_if_unchanged_surface(
        Some(&args.if_unchanged),
        "--if-unchanged",
        "`br coordination status --json` (assessment.updated_at)",
    )?
    .ok_or_else(|| BeadsError::internal("reclaim missing required ownership revision"))?;
    let beads_dir = config::discover_beads_dir_with_cli(cli)?;
    validate_reclaim_workspace(args.expected_workspace.as_deref(), &beads_dir)?;
    if pre_opened.is_none() {
        *pre_opened = Some(config::open_storage_with_cli(&beads_dir, cli)?);
    }
    let storage_ctx = pre_opened
        .as_mut()
        .ok_or_else(|| BeadsError::internal("reclaim missing open storage handle"))?;
    validate_reclaim_workspace(
        args.expected_workspace.as_deref(),
        &storage_ctx.paths.beads_dir,
    )?;
    super::auto_import_storage_ctx_if_stale(storage_ctx, cli)?;
    let config_layer = storage_ctx.load_config(cli)?;
    let resolver = IdResolver::new(ResolverConfig::with_prefix(
        config::id_config_from_layer(&config_layer).prefix,
    ));
    let id = super::resolve_issue_id(&storage_ctx.storage, &resolver, &args.id)?;
    let issue = storage_ctx
        .storage
        .get_issue(&id)?
        .ok_or_else(|| BeadsError::IssueNotFound { id: id.clone() })?;
    if issue.assignee.as_deref().map(str::trim) != Some(expected_assignee)
        || issue.updated_at != expected_updated_at
    {
        return Err(BeadsError::claim_conflict(
            &id,
            Some(expected_assignee),
            issue.assignee.as_deref(),
            Some(expected_updated_at),
            Some(issue.updated_at),
        ));
    }
    let now = Utc::now();
    SqliteStorage::validate_claim_target(&issue, now)?;
    if !is_coordination_claim(&issue, now) {
        return Err(BeadsError::validation(
            "reclaim",
            "issue is not a live assigned claim",
        ));
    }

    let assessment = load_reclaim_assessment(args, &issue, &storage_ctx.storage)?;
    let update = UpdateArgs {
        ids: vec![id],
        claim: true,
        reclaim: Some(ClaimReclaimGuard {
            expected_assignee: expected_assignee.to_string(),
            expected_updated_at,
            owner_kind: assessment.owner_kind,
            owner_last_active_at: assessment.owner_last_active_at,
            reservation: assessment.reservation.clone(),
        }),
        if_unchanged: Some(args.if_unchanged.clone()),
        transition_comment: (issue.status != Status::InProgress)
            .then(|| reclaim_audit_message(&assessment)),
        ..UpdateArgs::default()
    };
    let mut explicit_actor_cli = cli.clone();
    explicit_actor_cli.actor = Some(actor.to_string());
    super::update::execute_with_storage(&update, &explicit_actor_cli, ctx, pre_opened)
}

/// Refuse a changed workspace authority before inspecting or transferring a claim.
///
/// # Errors
///
/// Returns a validation error if the captured workspace cannot be resolved or
/// differs from the workspace selected for the handoff.
pub fn validate_reclaim_workspace(expected: Option<&Path>, actual: &Path) -> Result<()> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let resolve = |path: &Path| {
        fs::canonicalize(path).map_err(|err| {
            BeadsError::validation(
                "expected-workspace",
                format!("cannot resolve reclaim workspace {}: {err}", path.display()),
            )
        })
    };
    let expected = resolve(expected)?;
    let actual = resolve(actual)?;
    if actual != expected {
        return Err(BeadsError::validation_with_hint(
            "expected-workspace",
            format!(
                "coordination workspace changed: expected {}, resolved {}",
                expected.display(),
                actual.display(),
            ),
            "Inspect the database path and workspace redirects, then regenerate advice from the intended workspace. Do not remove the workspace guard to force a handoff.",
        ));
    }
    Ok(())
}

fn load_reclaim_assessment(
    args: &CoordinationReclaimArgs,
    issue: &Issue,
    storage: &SqliteStorage,
) -> Result<crate::coordination::ClaimAssessment> {
    let snapshots = SnapshotContext::from_args(&CoordinationStatusArgs {
        owner_kind: args.owner_kind,
        reservations: Some(args.reservations.clone()),
        agents: args.agents.clone(),
        ..CoordinationStatusArgs::default()
    })?;
    // A display limit must never conceal a path reservation at mutation time.
    let comments = storage.get_comments(&issue.id)?;
    let now = Utc::now();
    let owner_kind = snapshots.owner_kind_for(issue.assignee.as_deref(), args.owner_kind);
    let reservation =
        snapshots.reservation_for(&issue.id, issue.assignee.as_deref(), &comments, now);
    let assessment = assess_claim(ClaimAssessmentInput {
        assignee: issue.assignee.clone(),
        updated_at: issue.updated_at,
        now,
        owner_kind,
        owner_last_active_at: snapshots
            .agent_for(issue.assignee.as_deref())
            .map(|agent| agent.last_active_ts),
        reservation,
    });
    if !reclaim_allowed_by_policy(&assessment) {
        return Err(BeadsError::validation_with_hint(
            "reclaim",
            format!(
                "issue {} is not eligible for reclaim: {} (owner_kind={owner_kind:?})",
                issue.id,
                assessment.classification.as_str()
            ),
            "Inspect the owner and current reservations, then regenerate coordination advice. Human and unknown owners require human coordination.",
        ));
    }
    Ok(assessment)
}

/// Execute `br coordination status`.
///
/// # Errors
///
/// Returns an error if the workspace cannot be opened or read.
pub fn execute_status(
    args: &CoordinationStatusArgs,
    cli: &config::CliOverrides,
    outer_ctx: &OutputContext,
) -> Result<()> {
    let beads_dir = config::discover_beads_dir_with_cli(cli)?;
    execute_status_inner(args, cli, outer_ctx, &beads_dir, None)
}

/// Execute `br coordination status` using the caller's pre-opened storage.
///
/// # Errors
///
/// Returns an error if coordination rows cannot be loaded.
pub fn execute_status_with_storage_ctx(
    args: &CoordinationStatusArgs,
    cli: &config::CliOverrides,
    outer_ctx: &OutputContext,
    beads_dir: &Path,
    storage_ctx: &config::OpenStorageResult,
) -> Result<()> {
    execute_status_inner(args, cli, outer_ctx, beads_dir, Some(storage_ctx))
}

fn execute_status_inner(
    args: &CoordinationStatusArgs,
    cli: &config::CliOverrides,
    outer_ctx: &OutputContext,
    beads_dir: &Path,
    preloaded_storage_ctx: Option<&config::OpenStorageResult>,
) -> Result<()> {
    let owned_storage_ctx = if preloaded_storage_ctx.is_some() {
        None
    } else {
        Some(config::open_storage_with_cli(beads_dir, cli)?)
    };
    let storage_ctx = preloaded_storage_ctx
        .or(owned_storage_ctx.as_ref())
        .ok_or_else(|| BeadsError::internal("coordination status missing open storage handle"))?;
    let storage = &storage_ctx.storage;

    let output_format = resolve_output_format_basic_with_outer_mode(
        args.format,
        outer_ctx.inherited_output_mode(),
        args.robot,
    );
    let mut snapshots = SnapshotContext::from_args(args)?;
    snapshots.bind_command_context(args, &storage_ctx.paths)?;
    let quiet = cli.quiet.unwrap_or(false);
    let ctx = OutputContext::from_output_format(output_format, quiet, true);
    if matches!(ctx.mode(), OutputMode::Quiet) {
        return Ok(());
    }

    let owner_kind = owner_kind_from_arg(args.owner_kind);
    let generated_at = Utc::now();
    let output = if snapshots.has_snapshots() {
        build_coordination_status_output(
            storage,
            owner_kind,
            args.comments,
            &snapshots,
            generated_at,
        )?
    } else {
        build_coordination_status_without_snapshots(
            storage,
            owner_kind,
            args.comments,
            generated_at,
        )?
    };

    match output_format {
        OutputFormat::Json => ctx.json_pretty(&output),
        OutputFormat::Toon => ctx.toon_with_stats(&output, args.stats),
        OutputFormat::Text | OutputFormat::Csv => print_text_output(&output),
    }

    Ok(())
}

/// Build the shared coordination status envelope without offline Agent Mail
/// snapshots. MCP serve uses this path to mirror `br coordination status --json`
/// while keeping the resource read-only and filesystem-local.
pub(crate) fn build_coordination_status_without_snapshots(
    storage: &SqliteStorage,
    owner_kind: ClaimOwnerKind,
    comment_limit: usize,
    generated_at: DateTime<Utc>,
) -> Result<CoordinationStatusOutput> {
    build_coordination_status_output(
        storage,
        owner_kind,
        comment_limit,
        &SnapshotContext::default(),
        generated_at,
    )
}

fn build_coordination_status_output(
    storage: &SqliteStorage,
    owner_kind: ClaimOwnerKind,
    comment_limit: usize,
    snapshots: &SnapshotContext,
    generated_at: DateTime<Utc>,
) -> Result<CoordinationStatusOutput> {
    // A claim is any in-progress bead, plus any *assigned* bead that is still
    // live work: a ready-group status such as `rework` keeps its assignee and
    // refuses other agents' `--claim`, so it must be visible here or the
    // reclaim protocol can never start for it (GitHub #519).
    let workflow = storage.workflow_policy();
    let ready_statuses = workflow.ready_status_group();
    let filters = ListFilters {
        include_deferred: true,
        sort: Some("updated_at".to_string()),
        ..ListFilters::default()
    };
    let mut issues: Vec<Issue> = Vec::new();
    for issue in storage.list_issues(&filters)? {
        // A claim waiting on an open blocker cannot change hands: claiming
        // refuses it with the same start-blocker check, so a reclaim would
        // only fail. Leave it out, as a future deferral is (GitHub #635,
        // #659); `br blocked` lists it with its blockers.
        if is_coordination_claim(&issue, generated_at)
            && storage.get_start_blockers(&issue.id)?.is_empty()
        {
            issues.push(issue);
        }
    }
    let issue_ids = issues
        .iter()
        .map(|issue| issue.id.clone())
        .collect::<Vec<_>>();
    let labels_by_issue = storage.get_labels_for_issues(&issue_ids)?;
    let (dependency_counts, dependent_counts) =
        storage.count_relation_counts_for_issues(&issue_ids)?;
    let comments_by_issue = if snapshots
        .reservations
        .as_ref()
        .is_some_and(|reservations| !reservations.is_empty())
    {
        // Display limits must not change the ownership decision. Old comments
        // can still name paths covered by a current reservation. Keep this a
        // batched read, and bound only the excerpts included in the output.
        storage.get_comments_for_issues(&issue_ids)?
    } else {
        storage.get_latest_comments_for_issues(&issue_ids, comment_limit)?
    };

    let claims: Vec<CoordinationClaimRow> = issues
        .into_iter()
        .map(|issue| {
            let issue_id = issue.id.clone();
            let comments = comments_by_issue
                .get(&issue_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let agent = snapshots.agent_for(issue.assignee.as_deref());
            let reservation = snapshots.reservation_for(
                &issue_id,
                issue.assignee.as_deref(),
                comments,
                generated_at,
            );
            let owner_kind = if owner_kind != ClaimOwnerKind::Human && agent.is_some() {
                ClaimOwnerKind::SwarmAgent
            } else {
                owner_kind
            };
            build_claim_row(
                issue,
                ClaimRowContext {
                    owner_kind,
                    reservation,
                    agent,
                    generated_at,
                    labels: labels_by_issue.get(&issue_id).cloned().unwrap_or_default(),
                    dependency_count: dependency_counts.get(&issue_id).copied().unwrap_or(0),
                    dependent_count: dependent_counts.get(&issue_id).copied().unwrap_or(0),
                    comments,
                    comment_limit,
                    command_context: snapshots.command_context.as_ref(),
                },
            )
        })
        .collect();
    let workspace = workspace_counts(storage, &ready_statuses)?;

    let mut output = CoordinationStatusOutput::new(generated_at, workspace, claims);
    // GitHub #384 phase 6: capacity occupancy, absent when unconfigured.
    output.capacity = storage
        .capacity_snapshot()?
        .into_iter()
        .map(crate::format::CapacityStat::from_snapshot)
        .collect();
    Ok(output)
}

struct ClaimRowContext<'a> {
    owner_kind: ClaimOwnerKind,
    reservation: ReservationEvidence,
    agent: Option<AgentMailAgentSnapshot>,
    generated_at: DateTime<Utc>,
    labels: Vec<String>,
    dependency_count: usize,
    dependent_count: usize,
    comments: &'a [Comment],
    comment_limit: usize,
    command_context: Option<&'a ReclaimCommandContext>,
}

fn build_claim_row(issue: Issue, context: ClaimRowContext<'_>) -> CoordinationClaimRow {
    let latest_comments = latest_comments(context.comments, context.comment_limit);
    let issue_id = issue.id;
    let assessment = assess_claim(ClaimAssessmentInput {
        assignee: issue.assignee.clone(),
        updated_at: issue.updated_at,
        now: context.generated_at,
        owner_kind: context.owner_kind,
        owner_last_active_at: context.agent.as_ref().map(|agent| agent.last_active_ts),
        reservation: context.reservation,
    });
    let advisory = advisory_for_claim(&issue_id, &assessment, context.command_context);
    let issue = CoordinationIssueRow {
        id: issue_id,
        title: issue.title,
        status: issue.status,
        priority: issue.priority,
        issue_type: issue.issue_type,
        labels: context.labels,
        dependency_count: context.dependency_count,
        dependent_count: context.dependent_count,
        latest_comments,
    };

    CoordinationClaimRow {
        issue,
        agent: context.agent,
        assessment,
        reclaim_allowed_by_policy: advisory.reclaim_allowed_by_policy,
        required_human_confirmation: advisory.required_human_confirmation,
        evidence_summary: advisory.evidence_summary,
        suggested_commands: advisory.suggested_commands,
    }
}

#[derive(Default)]
struct SnapshotContext {
    reservations: Option<Vec<AgentMailReservationSnapshot>>,
    agents_by_name: HashMap<String, AgentMailAgentSnapshot>,
    command_context: Option<ReclaimCommandContext>,
}

impl SnapshotContext {
    fn from_args(args: &CoordinationStatusArgs) -> Result<Self> {
        let reservations = args
            .reservations
            .as_deref()
            .map(|path| read_snapshot_rows(path, "reservation", "reservations"))
            .transpose()?;
        let agents: Vec<AgentMailAgentSnapshot> = args
            .agents
            .as_deref()
            .map(|path| read_snapshot_rows(path, "agent", "agents"))
            .transpose()?
            .unwrap_or_default();
        let mut agents_by_name = HashMap::<String, AgentMailAgentSnapshot>::new();
        for agent in agents {
            let name = agent_key(&agent.name);
            if name.is_empty() {
                return Err(BeadsError::validation(
                    "coordination_snapshot",
                    "agent snapshot contains an empty owner name",
                ));
            }
            // Merged exports can contain multiple sightings of the same owner.
            // Input order must never let an older row hide positive liveness.
            match agents_by_name.entry(name) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if agent.last_active_ts > entry.get().last_active_ts {
                        entry.insert(agent);
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(agent);
                }
            }
        }

        Ok(Self {
            reservations,
            agents_by_name,
            command_context: None,
        })
    }

    fn bind_command_context(
        &mut self,
        args: &CoordinationStatusArgs,
        paths: &config::ConfigPaths,
    ) -> Result<()> {
        self.command_context = args
            .reservations
            .as_deref()
            .map(|reservations| -> Result<ReclaimCommandContext> {
                Ok(ReclaimCommandContext {
                    beads_dir: absolute_command_path(&paths.beads_dir)?,
                    db_path: absolute_command_path(&paths.db_path)?,
                    jsonl_path: absolute_command_path(&paths.jsonl_path)?,
                    cache_dir: absolute_command_path(&crate::util::resolve_cache_dir(
                        &paths.beads_dir,
                    ))?,
                    reservations: absolute_command_path(reservations)?,
                    agents: args
                        .agents
                        .as_deref()
                        .map(absolute_command_path)
                        .transpose()?,
                    owner_kind: owner_kind_from_arg(args.owner_kind),
                })
            })
            .transpose()?;
        Ok(())
    }

    fn agent_for(&self, assignee: Option<&str>) -> Option<AgentMailAgentSnapshot> {
        assignee
            .map(agent_key)
            .and_then(|key| self.agents_by_name.get(&key).cloned())
    }

    fn owner_kind_for(
        &self,
        assignee: Option<&str>,
        assumed: CoordinationOwnerKindArg,
    ) -> ClaimOwnerKind {
        let assumed = owner_kind_from_arg(assumed);
        if assumed != ClaimOwnerKind::Human && self.agent_for(assignee).is_some() {
            ClaimOwnerKind::SwarmAgent
        } else {
            assumed
        }
    }

    const fn has_reservation_snapshot(&self) -> bool {
        self.reservations.is_some()
    }

    fn has_snapshots(&self) -> bool {
        self.has_reservation_snapshot() || !self.agents_by_name.is_empty()
    }

    fn reservation_for(
        &self,
        issue_id: &str,
        assignee: Option<&str>,
        comments: &[Comment],
        now: DateTime<Utc>,
    ) -> ReservationEvidence {
        reservation_evidence_from_snapshots(
            issue_id,
            assignee,
            comments,
            self.reservations.as_deref(),
            now,
        )
    }
}

fn absolute_command_path(path: &Path) -> Result<String> {
    // Keep the logical filename: exporters may refresh a symlink to a new
    // snapshot generation. Canonicalizing would pin advice to the old target.
    let absolute = std::path::absolute(path).map_err(|err| {
        BeadsError::validation(
            "coordination_command",
            format!("failed to resolve command path {}: {err}", path.display()),
        )
    })?;
    absolute.to_str().map(str::to_string).ok_or_else(|| {
        BeadsError::validation(
            "coordination_command",
            "command paths must be valid UTF-8 for executable advice",
        )
    })
}

fn agent_key(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn read_snapshot_rows<T>(path: &Path, kind: &str, array_key: &str) -> Result<Vec<T>>
where
    T: DeserializeOwned,
{
    let raw = fs::read_to_string(path).map_err(|err| {
        BeadsError::validation(
            "coordination_snapshot",
            format!("failed to read {kind} snapshot {}: {err}", path.display()),
        )
    })?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(BeadsError::validation_with_hint(
            "coordination_snapshot",
            format!("{kind} snapshot {} is empty or incomplete", path.display()),
            "Refresh the snapshot. Use an explicit JSON [] for a verified empty export; an empty file does not prove absence of activity.",
        ));
    }

    match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => parse_snapshot_value(value, path, kind, array_key),
        Err(json_error) => parse_snapshot_jsonl(trimmed, path, kind).map_err(|line_error| {
            BeadsError::validation(
                "coordination_snapshot",
                format!(
                    "failed to parse {kind} snapshot {} as JSON ({json_error}) or JSONL ({line_error})",
                    path.display()
                ),
            )
        }),
    }
}

fn parse_snapshot_value<T>(value: Value, path: &Path, kind: &str, array_key: &str) -> Result<Vec<T>>
where
    T: DeserializeOwned,
{
    match value {
        Value::Array(_) => serde_json::from_value(value).map_err(|err| {
            BeadsError::validation(
                "coordination_snapshot",
                format!("invalid {kind} snapshot array {}: {err}", path.display()),
            )
        }),
        Value::Object(mut object) => {
            if let Some(rows) = object.remove(array_key) {
                return serde_json::from_value(rows).map_err(|err| {
                    BeadsError::validation(
                        "coordination_snapshot",
                        format!(
                            "invalid {kind} snapshot field `{array_key}` in {}: {err}",
                            path.display()
                        ),
                    )
                });
            }
            serde_json::from_value(Value::Object(object))
                .map(|row| vec![row])
                .map_err(|err| {
                    BeadsError::validation(
                        "coordination_snapshot",
                        format!("invalid {kind} snapshot object {}: {err}", path.display()),
                    )
                })
        }
        _ => Err(BeadsError::validation(
            "coordination_snapshot",
            format!(
                "{kind} snapshot {} must be a JSON object, JSON array, or JSONL stream",
                path.display()
            ),
        )),
    }
}

fn parse_snapshot_jsonl<T>(
    raw: &str,
    path: &Path,
    kind: &str,
) -> std::result::Result<Vec<T>, String>
where
    T: DeserializeOwned,
{
    let mut rows = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row = serde_json::from_str(trimmed).map_err(|err| {
            format!(
                "line {} in {} is not a valid {kind} row: {err}",
                idx + 1,
                path.display()
            )
        })?;
        rows.push(row);
    }
    Ok(rows)
}

fn latest_comments(comments: &[Comment], limit: usize) -> Vec<CoordinationComment> {
    comments
        .iter()
        .rev()
        .take(limit)
        .map(CoordinationComment::from)
        .collect()
}

/// Whether an issue is a live claim to classify: not deferred to a future date,
/// and either in progress or assigned in a live non-blocked status (GitHub #519, #635).
fn is_coordination_claim(issue: &Issue, now: DateTime<Utc>) -> bool {
    // Future-deferred issues are parked and rejected by `validate_claim_target`,
    // so coordination status must never classify them as reclaimable claims.
    if issue.defer_until.is_some_and(|until| until > now) {
        return false;
    }
    if issue.status == Status::InProgress {
        return true;
    }
    let assigned = issue
        .assignee
        .as_deref()
        .is_some_and(|assignee| !assignee.trim().is_empty());
    assigned
        && !matches!(
            issue.status,
            Status::Closed
                | Status::Tombstone
                | Status::Deferred
                | Status::Pinned
                | Status::Blocked
        )
}

fn workspace_counts(
    storage: &SqliteStorage,
    ready_statuses: &[String],
) -> Result<CoordinationWorkspaceCounts> {
    // Honour `workflow.status_groups.ready` exactly as `br ready` does.
    let ready_filters = ReadyFilters {
        ready_statuses: ready_statuses.to_vec(),
        ..ReadyFilters::default()
    };
    Ok(CoordinationWorkspaceCounts {
        open: status_count(storage, &Status::Open)?,
        ready: storage
            .get_ready_issues_for_command_output(&ready_filters, ReadySortPolicy::Priority)?
            .len(),
        blocked: storage.get_blocked_ids()?.len(),
        in_progress: status_count(storage, &Status::InProgress)?,
        deferred: status_count(storage, &Status::Deferred)?,
        closed: status_count(storage, &Status::Closed)?,
    })
}

fn status_count(storage: &SqliteStorage, status: &Status) -> Result<usize> {
    storage.count_issues_with_filters(&ListFilters {
        statuses: Some(vec![status.clone()]),
        include_closed: matches!(status, &Status::Closed | &Status::Tombstone),
        include_deferred: matches!(status, &Status::Deferred),
        ..ListFilters::default()
    })
}

const fn owner_kind_from_arg(arg: CoordinationOwnerKindArg) -> ClaimOwnerKind {
    match arg {
        CoordinationOwnerKindArg::SwarmAgent => ClaimOwnerKind::SwarmAgent,
        CoordinationOwnerKindArg::Human => ClaimOwnerKind::Human,
        CoordinationOwnerKindArg::Unknown => ClaimOwnerKind::Unknown,
    }
}

fn print_text_output(output: &CoordinationStatusOutput) {
    println!(
        "Coordination status ({} claim{}):",
        output.summary.total_claims,
        if output.summary.total_claims == 1 {
            ""
        } else {
            "s"
        }
    );
    println!(
        "Workspace: open {} | ready {} | blocked {} | deferred {} | closed {}",
        output.summary.workspace.open,
        output.summary.workspace.ready,
        output.summary.workspace.blocked,
        output.summary.workspace.deferred,
        output.summary.workspace.closed
    );

    if output.claims.is_empty() {
        println!("No claims.");
        return;
    }

    for claim in &output.claims {
        let issue_id = sanitize_terminal_inline(&claim.issue.id);
        println!(
            "- {} [{} {}] {}",
            issue_id,
            claim.issue.priority,
            claim.issue.issue_type,
            truncate_title(&claim.issue.title, 72)
        );
        println!(
            "  assignee: {} | age: {}m | classification: {} | next_action: {}",
            claim
                .assessment
                .assignee
                .as_deref()
                .map(sanitize_terminal_inline)
                .unwrap_or_else(|| "(unassigned)".into()),
            claim.assessment.updated_age_minutes,
            claim.assessment.classification.as_str(),
            claim.assessment.recommended_action.as_str()
        );
        println!(
            "  deps: {} | dependents: {} | labels: {}",
            claim.issue.dependency_count,
            claim.issue.dependent_count,
            text_labels(&claim.issue.labels)
        );
        if let Some(agent) = &claim.agent {
            println!(
                "  agent: {} | last_active: {} | contact: {}",
                sanitize_terminal_inline(&agent.name),
                agent.last_active_ts,
                sanitize_terminal_inline(&agent.contact_policy)
            );
        }
        if let Some((state, holder, provenance)) = reservation_text(&claim.assessment.reservation) {
            println!(
                "  reservation: {} holder={} path={} matched_on={}",
                state,
                sanitize_terminal_inline(holder),
                sanitize_terminal_inline(&provenance.path_pattern),
                text_match_reasons(provenance)
            );
        }
        println!(
            "  advisory: reclaim_allowed_by_policy={} | required_human_confirmation={} | evidence: {}",
            claim.reclaim_allowed_by_policy,
            claim.required_human_confirmation,
            sanitize_terminal_inline(&claim.evidence_summary)
        );
        for command in &claim.suggested_commands {
            println!(
                "  suggested_command: {}",
                sanitize_terminal_inline(&command.command)
            );
        }
        if let Some(comment) = claim.issue.latest_comments.first() {
            println!(
                "  latest_comment: {}: {}",
                sanitize_terminal_inline(&comment.author),
                truncate_title(&comment.text, 96)
            );
        }
    }
}

fn text_labels(labels: &[String]) -> String {
    if labels.is_empty() {
        return "(none)".to_string();
    }

    labels
        .iter()
        .map(|label| sanitize_terminal_inline(label).into_owned())
        .collect::<Vec<_>>()
        .join(",")
}

fn reservation_text(
    reservation: &ReservationEvidence,
) -> Option<(&'static str, &str, &ReservationEvidenceProvenance)> {
    match reservation {
        ReservationEvidence::Active {
            holder,
            provenance: Some(provenance),
            ..
        } => Some(("active", holder, provenance)),
        ReservationEvidence::Expired {
            holder,
            provenance: Some(provenance),
            ..
        } => Some(("expired", holder, provenance)),
        _ => None,
    }
}

fn text_match_reasons(provenance: &ReservationEvidenceProvenance) -> String {
    provenance
        .matched_on
        .iter()
        .map(|reason| reason.as_str())
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::{
        ClaimRowContext, SnapshotContext, build_claim_row, is_coordination_claim, latest_comments,
        owner_kind_from_arg, parse_snapshot_value,
    };
    use crate::cli::CoordinationOwnerKindArg;
    use crate::coordination::{
        AgentMailAgentSnapshot, AgentMailReservationSnapshot, ClaimClassification, ClaimOwnerKind,
        RecommendedAction, ReservationEvidence,
    };
    use crate::model::{Comment, Issue, IssueType, Priority, Status};
    use chrono::{Duration, TimeZone, Utc};
    use serde_json::json;
    use std::path::Path;

    fn now() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 8, 9, 0, 0)
            .single()
            .expect("valid timestamp")
    }

    fn issue(updated_at: chrono::DateTime<Utc>, assignee: Option<&str>) -> Issue {
        Issue {
            id: "bd-claim".to_string(),
            title: "Claimed issue".to_string(),
            status: Status::InProgress,
            priority: Priority(1),
            issue_type: IssueType::Task,
            assignee: assignee.map(str::to_string),
            updated_at,
            ..Issue::default()
        }
    }

    #[test]
    fn build_claim_row_uses_shared_no_snapshot_classification() {
        let row = build_claim_row(
            issue(now() - Duration::hours(2), Some("TopazFox")),
            ClaimRowContext {
                owner_kind: ClaimOwnerKind::SwarmAgent,
                reservation: ReservationEvidence::NoSnapshot,
                agent: None,
                generated_at: now(),
                labels: vec!["coordination".to_string()],
                dependency_count: 2,
                dependent_count: 3,
                comments: &[],
                comment_limit: 2,
                command_context: None,
            },
        );

        assert_eq!(row.issue.id, "bd-claim");
        assert_eq!(row.issue.labels, ["coordination"]);
        assert_eq!(row.issue.dependency_count, 2);
        assert_eq!(row.issue.dependent_count, 3);
        assert_eq!(
            row.assessment.classification,
            ClaimClassification::NoMailSnapshot
        );
        assert_eq!(
            row.assessment.recommended_action,
            RecommendedAction::InspectMail
        );
        assert!(!row.reclaim_allowed_by_policy);
        assert!(row.suggested_commands.is_empty());
    }

    #[test]
    fn latest_comments_are_newest_first_and_bounded() {
        let comments = vec![
            Comment {
                id: 1,
                issue_id: "bd-claim".to_string(),
                author: "a".to_string(),
                body: "old".to_string(),
                created_at: now() - Duration::hours(2),
                revision: None,
            },
            Comment {
                id: 2,
                issue_id: "bd-claim".to_string(),
                author: "b".to_string(),
                body: "new".to_string(),
                created_at: now(),
                revision: None,
            },
        ];

        let latest = latest_comments(&comments, 1);

        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].text, "new");
    }

    #[test]
    fn owner_kind_arg_maps_to_coordination_policy() {
        assert_eq!(
            owner_kind_from_arg(CoordinationOwnerKindArg::Human),
            ClaimOwnerKind::Human
        );
        assert_eq!(
            owner_kind_from_arg(CoordinationOwnerKindArg::Unknown),
            ClaimOwnerKind::Unknown
        );
    }

    #[test]
    fn snapshot_context_matches_agent_names_case_insensitively() {
        let mut context = SnapshotContext::default();
        context.agents_by_name.insert(
            "topazfox".to_string(),
            AgentMailAgentSnapshot {
                name: "TopazFox".to_string(),
                task_description: "coordination work".to_string(),
                last_active_ts: now(),
                contact_policy: "auto".to_string(),
            },
        );

        let agent = context
            .agent_for(Some(" topazFOX "))
            .expect("agent snapshot should match");

        assert_eq!(agent.name, "TopazFox");
    }

    #[test]
    fn snapshot_context_reports_reservation_snapshot_presence() {
        let mut context = SnapshotContext::default();
        assert!(!context.has_reservation_snapshot());

        context.reservations = Some(Vec::new());
        assert!(context.has_reservation_snapshot());
    }

    #[test]
    fn parse_snapshot_value_rejects_malformed_rows() {
        let value = json!({
            "reservations": [
                {
                    "holder": "TopazFox",
                    "path_pattern": "src/coordination.rs"
                }
            ]
        });

        let result = parse_snapshot_value::<AgentMailReservationSnapshot>(
            value,
            Path::new("reservations.json"),
            "reservation",
            "reservations",
        );

        assert!(result.is_err(), "missing timestamp fields must be invalid");
    }

    #[test]
    fn coordination_claim_excludes_blocked_and_future_deferred_issues() {
        let reference_time = now();

        let mut blocked_assigned = issue(reference_time - Duration::hours(2), Some("alice"));
        blocked_assigned.status = Status::Blocked;
        assert!(
            !is_coordination_claim(&blocked_assigned, reference_time),
            "blocked issues must not be classified as reclaimable claims"
        );

        let mut open_future_deferred = issue(reference_time - Duration::hours(2), Some("alice"));
        open_future_deferred.status = Status::Open;
        open_future_deferred.defer_until = Some(reference_time + Duration::days(30));
        assert!(
            !is_coordination_claim(&open_future_deferred, reference_time),
            "open issues with future defer_until must not be classified as claims"
        );

        let mut in_progress_future_deferred =
            issue(reference_time - Duration::hours(2), Some("alice"));
        in_progress_future_deferred.status = Status::InProgress;
        in_progress_future_deferred.defer_until = Some(reference_time + Duration::hours(4));
        assert!(
            !is_coordination_claim(&in_progress_future_deferred, reference_time),
            "future-deferred in_progress issues cannot be reclaimed and must be excluded"
        );

        let mut open_past_deferred = issue(reference_time - Duration::hours(2), Some("alice"));
        open_past_deferred.status = Status::Open;
        open_past_deferred.defer_until = Some(reference_time - Duration::hours(1));
        assert!(
            is_coordination_claim(&open_past_deferred, reference_time),
            "assigned issues whose defer_until has elapsed are live claims again"
        );

        let mut rework_assigned = issue(reference_time - Duration::hours(2), Some("alice"));
        rework_assigned.status = Status::Custom("rework".to_string());
        assert!(
            is_coordination_claim(&rework_assigned, reference_time),
            "assigned ready-group statuses remain visible as claims (#519)"
        );
    }
}
