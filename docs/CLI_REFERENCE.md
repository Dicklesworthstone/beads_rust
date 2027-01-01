# br CLI Reference

Comprehensive reference for all `br` (beads_rust) commands.

---

## Table of Contents

- [Global Options](#global-options)
- [Cross-Project Routing](#cross-project-routing)
- [Core Commands](#core-commands)
  - [init](#init)
  - [create](#create)
  - [q (quick capture)](#q-quick-capture)
  - [list](#list)
  - [show](#show)
  - [update](#update)
  - [close](#close)
  - [reopen](#reopen)
  - [delete](#delete)
- [Query Commands](#query-commands)
  - [ready](#ready)
  - [blocked](#blocked)
  - [search](#search)
  - [count](#count)
  - [stale](#stale)
- [Organization Commands](#organization-commands)
  - [dep](#dep)
  - [graph](#graph)
  - [label](#label)
  - [epic](#epic)
  - [comments](#comments)
- [Workflow Commands](#workflow-commands)
  - [defer / undefer](#defer--undefer)
  - [orphans](#orphans)
  - [query (saved queries)](#query-saved-queries)
  - [gate](#gate)
  - [capacity](#capacity)
- [Sync & Config](#sync--config)
  - [sync](#sync)
  - [config](#config)
- [Agent Integration](#agent-integration)
  - [capabilities](#capabilities)
  - [robot-docs](#robot-docs)
  - [serve](#serve)
- [Diagnostics & Info](#diagnostics--info)
  - [agents](#agents)
  - [stats / status](#stats--status)
  - [doctor](#doctor)
  - [info](#info)
  - [where](#where)
  - [schema](#schema)
  - [version](#version)
  - [audit](#audit)
  - [history](#history)
  - [changelog](#changelog)
  - [lint](#lint)
- [Utilities](#utilities)
  - [upgrade](#upgrade)
  - [completions](#completions)
- [Exit Codes](#exit-codes)
- [Environment Variables](#environment-variables)
- [JSON Output Schemas](#json-output-schemas)

---

## Global Options

These options apply to all commands:

| Option | Description |
|--------|-------------|
| `--db <PATH>` | Database path (auto-discover `.beads/*.db` if not set) |
| `--actor <NAME>` | Actor name for audit trail |
| `--json` | Output as JSON (machine-readable) |
| `--no-daemon` | Force direct mode (no daemon) |
| `--no-auto-flush` | Skip automatic JSONL export after mutations |
| `--no-auto-import` | Skip startup import and read freshness checks; read the existing database |
| `--allow-stale` | Allow the existing database view when JSONL has changes awaiting import |
| `--lock-timeout <LOCK_TIMEOUT>` | SQLite busy/write-lock timeout in milliseconds |
| `--no-db` | Run issue operations from JSONL using a private in-memory database rebuilt on each invocation. Startup may still inspect a present database for pending-merge safety; doctor checks namespace evidence before that inspection and reports which consistency/recovery checks it skips. Loading cost grows with the whole JSONL; progress appears on an interactive stderr. For large workspaces prefer the default database-backed mode, which imports once and answers from SQLite |
| `-v, --verbose` | Increase logging verbosity (-v, -vv) |
| `-q, --quiet` | Quiet mode (errors only) |
| `--no-color` | Disable colored output |
| `-h, --help` | Print help |
| `-V, --version` | Print version |

By default, successful mutating commands auto-flush SQLite changes to
`.beads/issues.jsonl`, so the JSONL file is normally ready to stage after the
command completes. Use `--no-auto-flush` to skip that export for a single
command. `br sync --flush-only` remains useful as an idempotent final export
check before committing, after `--no-auto-flush`, after disabling auto-flush in
config, or during recovery.

---

## Cross-Project Routing

`br` can route explicit issue IDs to another workspace when their prefix matches
`.beads/routes.jsonl`. This is useful for town or multi-repository setups where
one project needs to inspect or update an issue owned by another project.

Each route is one JSON object per line:

```jsonl
{"prefix":"api-","path":"../api"}
{"prefix":"ops-","path":"/srv/projects/ops/.beads"}
```

Route resolution:

1. Extract the issue prefix before the final hyphen, including the hyphen, so
   hyphenated prefixes such as `document-intelligence-` route correctly.
2. Search the local `.beads/routes.jsonl`.
3. If a parent town root with `mayor/town.json` exists, search its
   `.beads/routes.jsonl`.
4. Resolve `path` as a project root or a direct `.beads`/`_beads` directory.
5. Follow a target `.beads/redirect` file when present.

Current route-aware commands include common issue-ID operations such as `show`,
`update`, `close`, `reopen`, `delete`, `defer`, `comments`, `label`, `dep`,
`graph`, `audit`, and `lint`. Routed write operations acquire the target
workspace's `.write.lock` and mutate the target workspace, not the caller's
local database.

Safety boundaries:

- Routing never runs git, copies repositories, or performs network sync.
- Routing is not real-time collaboration; each affected repository still needs
  its own normal `br sync --flush-only`/VCS commit flow.
- Routes are prefix dispatch rules. They do not import external issues into the
  local database.
- Cross-project dependency status checks use explicit IDs such as
  `external:api:api-123` plus config keys like `external_projects.api=../api`.

---

## Core Commands

### init

Initialize a beads workspace in the current directory.

```bash
br init [OPTIONS]
```

**Options:**
| Option | Description |
|--------|-------------|
| `--prefix <PREFIX>` | Issue ID prefix (e.g., "bd", "proj") |
| `--force` | Reinitialize an existing current-schema workspace, retaining its database records |
| `--backend <BACKEND>` | Backend type placeholder; currently ignored and always uses SQLite |

**Examples:**
```bash
# Initialize with default prefix
br init

# Initialize with custom prefix
br init --prefix myproj

# Reinitialize a current-schema workspace
br init --force
```

`init` validates the database it will actually use, including a cache-directory
target and the schema version in committed WAL frames. It refuses an existing
legacy, future, or unsupported database before changing tracker files; `--force`
does not authorize an unreviewed schema upgrade. Inspect that source with
`br doctor --json` and use `br doctor migrate-schema plan` to prepare a supported
lossless migration. Malformed startup metadata or a different global `--db`
route cannot bypass this check. A missing main file with retained WAL frames or
rollback data also requires an explicit recovery decision before initialization.

---

### create

Create a new issue.

```bash
br create [OPTIONS] [TITLE]
```

**Arguments:**
- `TITLE` - Issue title (can also use `--title-flag`)

**Options:**
| Option | Description |
|--------|-------------|
| `-t, --type <TYPE>` | Issue type (task, bug, feature, epic, chore, docs, question) |
| `-p, --priority <PRIORITY>` | Priority (0-4 or P0-P4, where 0=critical) |
| `-d, --description <TEXT>` | Issue description |
| `--acceptance-criteria <TEXT>` | Initial acceptance criteria, preserved verbatim |
| `--prerequisites <TEXT>` | Initial prerequisite checklist, separate from acceptance criteria and dependency edges; also applied to each issue in a markdown bulk import |
| `--slug <SLUG>` | Human-readable slug embedded in the generated ID (lowercase ASCII alphanumerics + single hyphens, capped at 48 chars; see [Slug normalization](#slug-normalization)) |
| `-a, --assignee <NAME>` | Assign to person |
| `--owner <EMAIL>` | Set owner email |
| `-l, --labels <LABELS>` | Labels (comma-separated) |
| `--parent <ID>` | Parent issue ID (creates parent-child dependency) |
| `--deps <DEPS>` | Dependencies (format: `type:id,type:id`) |
| `-e, --estimate <MINUTES>` | Time estimate in minutes |
| `--due <DATE>` | Due date (RFC3339 or relative like `+2d`, `tomorrow`) |
| `--defer <DATE>` | Time-gate the issue: keeps the status as-is and hides it from `br ready` until the date ([scheduled work](#defer--undefer)) |
| `--external-ref <REF>` | External reference (e.g., `gh-123`) |
| `--ephemeral` | Mark as ephemeral (not exported to JSONL) |
| `-s, --status <STATUS>` | Initial status (`open`, `deferred`, `in_progress`, `closed`) |
| `--dry-run` | Preview without creating |
| `--silent` | Output only issue ID |
| `-f, --file <PATH>` | Create issues from markdown file (bulk import) |

**Examples:**
```bash
# Simple task
br create "Fix login bug"

# High-priority bug with details
br create "Critical security issue" -t bug -p 0 -d "XSS vulnerability in form input"

# Feature with assignee and labels
br create "Add dark mode" -t feature -a alice -l "ui,enhancement"

# Task with due date
br create "Deploy to production" --due "+3d"

# Bulk import from markdown
br create -f issues.md

# Human-readable slug embedded in the ID
br create "Fix login bug on mobile" --slug "fix-login-mobile"
# → Created: <prefix>-fix-login-mobile-<hash>  (e.g., br-fix-login-mobile-8cda)
```

#### Slug normalization

The `--slug` flag embeds a normalized slug between the configured prefix and
the uniquifying hash suffix. Normalization rules (implemented in
`src/util/id.rs::normalize_slug`):

- Lowercased ASCII alphanumeric characters are kept.
- Runs of any other character (whitespace, punctuation, Unicode) collapse to a
  single hyphen.
- Leading and trailing hyphens are stripped.
- Length is capped at **48 characters** after normalization; if the cap leaves
  a trailing hyphen, that hyphen is also stripped.
- A slug that normalizes to an empty string falls back to the standard
  hash-only ID (no slug embedded).

Examples:

| Input | Normalized output | Resulting ID shape |
|-------|-------------------|--------------------|
| `"Fix Login Bug"` | `fix-login-bug` | `<prefix>-fix-login-bug-<hash>` |
| `"a/b/c"` | `a-b-c` | `<prefix>-a-b-c-<hash>` |
| `"café-résumé"` | `caf-r-sum` (Unicode dropped) | `<prefix>-caf-r-sum-<hash>` |
| `"!!!"` | `` (empty → fallback) | `<prefix>-<hash>` |

#### Downstream `--slug` integration

Three commits made `--slug` end-to-end:
- [`5c0af3d4`](https://github.com/Dicklesworthstone/beads_rust/commit/5c0af3d4) `feat(create): --slug for human-readable issue IDs (#283)` — the feature itself.
- [`f454486f`](https://github.com/Dicklesworthstone/beads_rust/commit/f454486f) `fix(sync): accept slugged IDs in prefix guard` — sync's prefix guard now tolerates slugged IDs during import/export.
- [`52ff1722`](https://github.com/Dicklesworthstone/beads_rust/commit/52ff1722) `feat(orphans): scan all candidate-issue prefixes when finding commit refs` — `br orphans` finds commit references to slugged IDs.

The full lifecycle round-trip (create with slug → show → update → close → orphans references) is verified by `tests/e2e_scripts/slug_round_trip.sh` (added by `beads_rust-l6xl`).

---

### q (quick capture)

Quick capture - create issue and print only the ID.

```bash
br q [OPTIONS] <TITLE>
```

Same options as `create`, but outputs only the issue ID for scripting.

**Example:**
```bash
# Capture and immediately assign
ISSUE=$(br q "Quick fix needed")
br update $ISSUE --assignee me
```

---

### list

List issues with filtering and sorting.

```bash
br list [OPTIONS]
```

**Filter Options:**
| Option | Description |
|--------|-------------|
| `-s, --status <STATUS>` | Filter by status (can repeat; `all` matches every status) |
| `-t, --type <TYPE>` | Filter by issue type (can repeat) |
| `--assignee <NAME>` | Filter by assignee |
| `--unassigned` | Show only unassigned issues |
| `--id <ID>` | Filter by specific IDs (can repeat) |
| `-l, --label <LABEL>` | Filter by label (AND logic, can repeat) |
| `--label-any <LABEL>` | Filter by label (OR logic, can repeat) |
| `--exclude-label <LABEL>` | Hide issues carrying this label (can repeat; any match hides). Applied after `--label`/`--label-any` |
| `-p, --priority <PRIORITY>` | Filter by priority (can repeat) |
| `--priority-min <N>` | Filter by minimum priority |
| `--priority-max <N>` | Filter by maximum priority |
| `--title-contains <TEXT>` | Title contains substring |
| `--desc-contains <TEXT>` | Description contains substring |
| `--notes-contains <TEXT>` | Notes contains substring |
| `-a, --all` | Include closed issues |
| `--deferred` | Include deferred issues |
| `--overdue` | Filter for overdue issues |

**Output Options:**
| Option | Description |
|--------|-------------|
| `--limit <N>` | Maximum results (0=unlimited; default: unlimited — the full work surface). Pass `--limit N` to cap. |
| `--sort <FIELD>` | Sort by: priority, created_at, updated_at, title |
| `-r, --reverse` | Reverse sort order |
| `--long` | Long output format |
| `--pretty` | Tree/pretty output format |
| `--tree` | Group children under parents with tree connectors (text output) |
| `--wrap` | Wrap long lines instead of truncating in text output |
| `--format <FMT>` | Output format: text, json, csv, toon |
| `--stats` | Show token savings stats when using TOON output |
| `--fields <FIELDS>` | Comma-separated column selection. Picks CSV columns for `--format csv`, and selects which keys appear in each row for `--json`/`--format toon` (see below) |

**`--fields` with JSON/TOON (agent payload control):**

`--fields` selects **columns**, never **rows**. The matching issues, the page
metadata (`total`, `limit`, `offset`, `has_more`) and the paging boundaries are
identical with and without it; only the keys present in each row change.
Unselected long text is never serialized — the row is built from the selection
rather than serialized in full and then trimmed.

Selectable keys: `id`, `title`, `status`, `priority`, `issue_type`, `assignee`,
`owner`, `created_at`, `updated_at`, `created_by`, `description`, `design`,
`acceptance_criteria`, `prerequisites`, `notes`, `closed_at`, `close_reason`,
`due_at`, `defer_until`, `estimated_minutes`, `external_ref`, `source_repo`,
`source_repo_path`, `labels`, `dependency_count`, `dependent_count`.

Selecting only `id`, `title`, `status`, `priority`, `issue_type`, `labels`,
`dependency_count` or `dependent_count` additionally lets `br list` read the
narrow projection instead of hydrating full records, the same projection the
plain text renderer already uses. Selecting any other key still projects the
output but reads full rows.

This is the `br list` counterpart to `br ready --brief`. `br list --json` has no
default limit (`DEFAULT_LIST_LIMIT` is 0), so on a large tracker it returns the
whole matching set with every long field; `--fields` is how an agent asks for a
payload proportional to the decision it is making.

```bash
# Lean rows for work selection, then read the one issue you pick
br list --json --fields id,title,status,priority,issue_type
br show <id>

# Relations without the long text
br list --json --fields id,title,labels,dependency_count,dependent_count
```

Unknown or empty selectors are rejected with the allowed list, and are
validated even when the result set is empty.

**Examples:**
```bash
# All open issues
br list

# High-priority bugs
br list -t bug -p 0 -p 1

# My assigned work
br list --assignee $(whoami)

# Export to CSV
br list --format csv --fields id,title,status,priority > issues.csv

# JSON for scripting
br list --json | jq '.issues[].id'
```

---

### show

Show detailed issue information.

```bash
br show [IDS]...
```

**Options:**
| Option | Description |
|--------|-------------|
| `--format <FMT>` | Output format: text, json, toon |
| `--wrap` | Wrap long lines instead of truncating in text output |
| `--stats` | Show token savings stats when using TOON output |

**Examples:**
```bash
# Show single issue
br show bd-abc123

# Show multiple issues
br show bd-abc123 bd-def456

# JSON output
br show bd-abc123 --json
```

---

### update

Update one or more issues.

```bash
br update [OPTIONS] [IDS]...
```

**Options:**
| Option | Description |
|--------|-------------|
| `--title <TEXT>` | Update title |
| `--description <TEXT>` | Update description |
| `--design <TEXT>` | Update design notes |
| `--acceptance-criteria <TEXT>` | Update acceptance criteria (whole field) |
| `--prerequisites <TEXT>` | Replace the prerequisite checklist verbatim (empty string clears); policy evaluates the proposed value in the same transaction as a status change |
| `--check-acceptance <ITEMS>` | Tick acceptance checklist items in place: 1-based numbers (`1,4,5`) or a text selector matching exactly one item; repeatable; atomic; never needs `--force` |
| `--uncheck-acceptance <ITEMS>` | Untick acceptance checklist items in place (same selectors) |
| `--add-acceptance <TEXT>` | Append an unchecked `- [ ] TEXT` criterion without rewriting the field; repeatable |
| `--notes <TEXT>` | Update additional notes (whole field) |
| `--append-notes <TEXT>` | Append a line to notes without rewriting the field: existing bytes are kept, the text starts on a new line (the field is created when empty); repeatable; re-running the same append is a no-op; conflicts with `--notes`; never needs `--force` |
| `--transition-comment <TEXT>` | Add a fresh comment atomically with a status transition |
| `-s, --status <STATUS>` | Change status |
| `--blocked-by-dependencies` | Declare dependency-only intent for a new `blocked` status with live blockers; later manual edits invalidate the declaration |
| `-p, --priority <N>` | Change priority |
| `-t, --type <TYPE>` | Change issue type |
| `--assignee <NAME>` | Assign (empty string clears) |
| `--owner <EMAIL>` | Set owner (empty string clears) |
| `--claim` | Atomic claim of unassigned work (assignee=actor + status=in_progress) |
| `--if-unchanged <UPDATED_AT>` | Apply only if the issue still carries this `updated_at` (see [lost updates](#if-unchanged-lost-updates) below); one issue at a time |
| `--force` | Force update even if issue is blocked; also required for a destructive rewrite of a non-empty description/design/acceptance-criteria/prerequisites/notes/agent-context value (see the overwrite guard below); never bypasses workflow requirements or capacity |
| `--due <DATE>` | Set due date (empty string clears) |
| `--defer <DATE>` | Set the `br ready` time gate; empty string clears it ([scheduled work](#defer--undefer)) |
| `--estimate <MINUTES>` | Set time estimate |
| `--add-label <LABEL>` | Add label(s) |
| `--remove-label <LABEL>` | Remove label(s) |
| `--set-labels <LABELS>` | Replace all labels |
| `--parent <ID>` | Reparent (empty string removes) |
| `--external-ref <REF>` | Set external reference |
| `--session <ID>` | Set `closed_by_session` when closing |

**Examples:**
```bash
# Claim a task
br update bd-abc123 --claim

# Change status
br update bd-abc123 -s in_progress

# Update multiple issues
br update bd-abc123 bd-def456 -p 1

# Add labels
br update bd-abc123 --add-label "urgent,reviewed"

# Append to notes without rewriting the field (never needs --force)
br update bd-abc123 --append-notes "decision: keep the WAL until the migration is verified"
```

`--claim` refuses work assigned to another actor with `CLAIM_CONFLICT` (exit `4`,
`retryable: false`). For an eligible abandoned owner, use the guarded
[`coordination reclaim`](#coordination-reclaim) handoff instead of clearing the
assignee. Normal claims retain their protection against another owner's work.

**Combined field and label updates.** When `update` combines fields with labels,
it applies both in one transaction across the selected issues in each workspace.
Labels follow the order add, remove, then replace (`--set-labels`).
Workflow transition gates evaluate the labels that this transaction will save,
so adding a conditional-gate label with `--status` requires that gate, and
removing it changes the prospective requirements. A gate, label-limit, or
revision-guard refusal rolls back the combined field and label changes.
Parent changes remain a subsequent operation.

With no other changes, repeated additions of existing labels, removals of absent
labels, and equivalent replacements leave issue timestamps and audit events
unchanged. Adding and then removing a new label still records both operations;
its net human label receipt is empty. The 64-label limit applies during additions,
before later removals or replacement.

**Overwrite guard for accumulating text fields (#467, #481).** `description`,
`design`, `acceptance_criteria`, `prerequisites`, `notes`, and `agent_context` build up over an
issue's life and are often supplied from shell variables, where an unset
variable or a truncated heredoc silently destroys the field. A whole-field
write (`--description`, `--design`, `--acceptance-criteria`, `--prerequisites`, `--notes`,
`--agent-context`) is therefore classified by what it would lose, per field
and per issue, using only the current and incoming values:

| Incoming value | Outcome |
|---|---|
| Field is empty, or the value is identical | Written silently |
| Keeps at least half the current length (in characters) and at least half the current words | Written silently (a revision) |
| Keeps at least half the length but fewer than half the words | Written, with a warning naming both lengths (a rewrite of comparable size) |
| Empty, or shorter than half the current length | Refused without `--force` (a destructive shrink) |

The refusal names the issue, the field, both lengths, and the percentage of
the current length the incoming value keeps; in `--json` mode the `hint`
field carries the fix. `--force` unlocks every guarded field for that call, so
prefer the in-place flags that never need it: `--append-notes`,
`--add-acceptance`, `--check-acceptance`, `--uncheck-acceptance`.

<a id="if-unchanged-lost-updates"></a>
**`--if-unchanged`: lost updates (#500).** The guard above asks whether a
value is destructive *on its face*. It cannot see the other failure: two
writers read the same field, each revises it, and the second write discards
the first — its value is nearly the same length and shares nearly all the same
words, because both derive from the same base, so on every axis it looks like
a legitimate revision and is written silently. Tightening the thresholds does
not reach it; the distinguishing fact is whether the writer's base was
current, which lives in the record rather than in either value.

```bash
token=$(br show bd-abc123 --json | jq -r '.[0].updated_at')
# ... revise the text ...
br update bd-abc123 --description "$revised" --if-unchanged "$token"
```

- **Match** — proceeds exactly as today, including the overwrite guard, which
  still runs in front of it. If a value would trip that guard *and* the token
  is stale, you hear about the guard first; both refusals are accurate and
  neither writes anything.
- **Mismatch** — nothing is written; exits **6** with
  `UPDATE_PRECONDITION_FAILED`, naming both timestamps so a caller can
  re-read and reapply rather than guess. The JSON error carries
  `expected_updated_at`, `actual_updated_at` and `written: false`, and is
  marked retryable.
- **Omitted** — today's behaviour, unchanged.

The token is checked inside the same write transaction as the update, so it
cannot go stale between the check and the write. It applies to the whole
record, not one field, and to one issue per invocation: a single `updated_at`
cannot describe two issues, so passing several IDs is refused rather than
checked against only the first.

It also guards edits that are not field writes — `--add-label`,
`--remove-label`, `--set-labels`, `--parent` and the acceptance-checklist
flags — so `br update <id> --add-label urgent --if-unchanged "$token"` refuses
on a stale token instead of applying the label. Passing the flag with no edit
at all is a verified no-op: a current token exits 0 and writes nothing (not
even `updated_at`), a stale one still exits 6.

`br close --if-unchanged` takes the same token with the same match/mismatch
behaviour, exit code and JSON error (#573). A close on a moved record is
refused before any other close check, so a caller whose read is stale hears
`UPDATE_PRECONDITION_FAILED` even if someone else has since closed the issue,
rather than an "already closed" skip computed from a record it never saw.

---

### close

Close one or more issues.

```bash
br close [OPTIONS] [IDS]...
```

**Options:**
| Option | Description |
|--------|-------------|
| `-r, --reason <TEXT>` | Close reason |
| `--transition-comment <TEXT>` | Add a fresh comment atomically with the close transition |
| `-f, --force` | Close even if blocked by open dependencies |
| `--suggest-next` | Return newly unblocked issues |
| `--if-unchanged <UPDATED_AT>` | Close only if the issue still carries this `updated_at` (same precondition as `update --if-unchanged`, see [lost updates](#if-unchanged-lost-updates)); one issue at a time |
| `--session <ID>` | Session ID for tracking |
| `--actor <NAME>` | Actor recorded durably as `closed_by` (global option) |
| `--agent-name <NAME>` | Closing agent name; overrides `BR_AGENT_NAME` |
| `--harness <NAME>` | Agent harness; overrides `BR_HARNESS` |
| `--model <NAME>` | Agent model; overrides `BR_MODEL` |
| `--robot` | Machine-readable output |

**Durable closure attribution:** A successful close records the resolved actor
as `closed_by` in both `br show <ID> --json` and `.beads/issues.jsonl`. The normal
actor resolution applies: explicit `--actor`, configured actor (including
`BD_ACTOR`), then `USER`, then `unknown`. When supplied, agent attribution is
also exported as `closed_by_agent_name`, `closed_by_harness`, and
`closed_by_model`. These fields are captured even without `policy.yaml` or
when its attribution requirement is off; policy still controls whether a
missing value blocks closure.

For example, closing with `--actor operator-a` and `BR_AGENT_NAME=agent-a`
preserves those distinct identities. JSONL import and merge carry the selected
closure's attribution to other machines without substituting the importing
actor. Reopening clears current closure attribution, and a subsequent close
records its own actor and optional metadata. Closing an already closed issue
does not replace its closer. Older JSONL records without attribution remain
valid and unattributed; import does not infer a closer from the creator,
assignee, local environment, or historical events. Deletion continues to use
the separate `deleted_by` field.

Additive reconciliation preserves local audit tables. If closure attribution
differs between the database and JSONL or belongs to a different closure, its
plan reports
`closure_attribution_requires_import`; use ordinary `sync --import-only` or
`sync --merge` to transfer the complete closure record. Matching attribution
for the same closure permits certification and the existing reviewed scalar
updates, such as changed notes, while leaving the closure metadata unchanged.
Additive reconciliation does not certify or discard attribution that it cannot
persist.

**Examples:**
```bash
# Close with reason
br close bd-abc123 -r "Completed in PR #42"

# Close only if nobody changed the issue since you read it (#573)
token=$(br show bd-abc123 --json | jq -r '.[0].updated_at')
br close bd-abc123 -r "Reviewed" --if-unchanged "$token"

# Close multiple
br close bd-abc123 bd-def456 -r "Sprint complete"

# Force close blocked issue
br close bd-abc123 --force

# Close and get next work
br close bd-abc123 --suggest-next --json
```

---

### reopen

Reopen a closed issue.

```bash
br reopen [OPTIONS] [IDS]...
```

**Options:**
| Option | Description |
|--------|-------------|
| `-r, --reason <TEXT>` | Reason for reopening, stored as a comment |
| `--robot` | Machine-readable output |

---

### delete

Delete an issue (creates tombstone).

```bash
br delete [OPTIONS] <IDS>...
```

**Options:**
| Option | Description |
|--------|-------------|
| `--reason <TEXT>` | Delete reason (default: `delete`) |
| `--from-file <PATH>` | Read IDs from file (one per line, `#` comments ignored) |
| `--cascade` | Delete dependents recursively |
| `--force` | Bypass dependent checks, orphaning dependents |
| `--hard` | Prune tombstones from JSONL immediately |
| `--dry-run` | Preview only, no changes |

---

## Query Commands

### ready

List issues ready to work on (unblocked, not deferred).

```bash
br ready [OPTIONS]
```

**Options:**
| Option | Description |
|--------|-------------|
| `--limit <N>` | Maximum results (0=unlimited; default: unlimited — the full ready set). Pass `--limit N` to cap. |
| `--assignee <NAME>` | Filter by assignee |
| `--unassigned` | Show only unassigned |
| `-l, --label <LABEL>` | Filter by label (AND logic) |
| `--label-any <LABEL>` | Filter by label (OR logic) |
| `--exclude-label <LABEL>` | Hide issues carrying this label (can repeat; any match hides). `--limit` applies after the exclusion |
| `-t, --type <TYPE>` | Filter by type |
| `-p, --priority <N>` | Filter by priority |
| `--sort <POLICY>` | Sort: hybrid (default), priority, oldest |
| `--include-deferred` | Include `deferred` issues and drop the `defer_until` time gate ([scheduled work](#defer--undefer)) |
| `--parent <ID>` | Filter to children of a parent issue |
| `-r, --recursive` | Include all descendants with `--parent` |
| `--wrap` | Wrap long lines instead of truncating in text output |
| `--format <FMT>` | Output format: text, json, toon |
| `--stats` | Show token savings stats when using TOON output |
| `--brief` | Omit long free-text fields from JSON/TOON output (see below) |
| `--robot` | Machine-readable output |

**`--brief` (agent work selection):**

JSON and TOON output hydrates the full issue record, including `description`,
`design`, `acceptance_criteria` and `notes`. On a large tracker those dominate
the payload: with 1,003 ready issues on a 10,000-issue workspace,
`br ready --json` returned 1,242,094 bytes and `description` alone accounted
for 1,002,000 of the 1,121,836 bytes of field content (89.3%).

`--brief` selects the same projection the text renderer already uses — `id`,
`title`, `status`, `priority`, `issue_type`, `created_at`, `updated_at` — which
is everything needed to *choose* work. Read the detail of the issue you picked
with `br show <id>`.

`--brief` changes which **columns** are hydrated, never which **rows** are
returned: the ready set, its order, and every filter behave identically. Note
`--robot` is an alias for `--json` and does not by itself reduce payload size.

**Examples:**
```bash
# My ready work
br ready --assignee $(whoami)

# Agent work selection: same rows, without the long free text
br ready --brief --json

# Unassigned high-priority
br ready --unassigned -p 0 -p 1

# JSON for agent integration
br ready --json --limit 10
```

**Configurable ready status group (`.beads/policy.yaml`):**

By default, `br ready` treats only `open` issues as actionable. Projects with a
review workflow can widen what "ready" means — so review-returned work (e.g.
`rework`) resurfaces through the same `br ready --json` entrypoint instead of
forcing workflow knowledge into every agent prompt:

```yaml
workflow:
  status_groups:
    ready:
      - open
      - rework
```

Semantics:
- **Default:** when `workflow.status_groups.ready` is absent (or empty), the
  group is `[open]` — exactly the pre-#354 behavior (zero change for existing
  repos).
- **Status preserved:** returned issues keep their real status, so a `rework`
  item still emits `{"status":"rework"}` in `--json`/`--format toon`/`--robot`.
- **Validation:** when `workflow.strict: true` (and `workflow.statuses` is set),
  every member of the ready group must be in `workflow.statuses`; an
  out-of-vocabulary member is rejected with a clear error. Without `strict`, the
  group is accepted as-is.
- **Deferred interaction:** the `defer_until` time-gate still applies to every
  non-`deferred` member of the group, so a configured member with a future
  `defer_until` stays out of `br ready` until it elapses. `--include-deferred`
  additionally surfaces `deferred` work and drops the time-gate, without
  double-counting `deferred` if it is also listed in the group.
- **Scope:** `br ready`, `br ready --json`, `br ready --robot`,
  `br ready --format toon`, and `br scheduler` all use the same ready group.

**Atomic workflow capacity (`.beads/policy.yaml`):**

Repository-level hard limits and transition-scoped admission guards are
configured under `workflow.capacity`. Every referenced status must be declared
in `workflow.statuses`; unknown fields, zero thresholds, undeclared references,
and a soft threshold greater than its hard threshold fail closed while loading
the policy.

```yaml
workflow:
  statuses: [open, in_progress, in_review, rework, closed]
  capacity:
    statuses:
      in_progress:
        hard: 3
    groups:
      active_work:
        statuses: [in_progress, in_review, rework]
        hard: 5
    admission:
      - name: drain_review_before_starting
        transitions:
          from: [open]
          to: [in_progress]
        require_below:
          statuses:
            in_review: 2
          groups:
            active_work: 5
```

- A hard limit of `N` admits the transition that reaches `N` and rejects a
  transition that would reach `N + 1`.
- Named groups count the union of their configured statuses without duplicate
  members.
- Admission requirements are exclusive: `in_review: 2` requires the
  prospective observed count to remain below 2 for matching transitions.
- Enforcement and mutation share one `BEGIN IMMEDIATE` transaction. Rejections
  therefore cannot race another writer and roll back every field in the update.
- Draining an overfull status/group is always allowed. JSONL import remains a
  state-replication path rather than a new-work admission path.
- Reaching a soft threshold still commits. Human output emits an actionable
  warning; JSON and TOON add a structured `warnings` array only when warnings
  exist, preserving the legacy success shape below the threshold.
- Each warning contains `issue_id`, `from_status`, `to_status`,
  `capacity_kind`, `capacity_name`, `scope`, optional `scope_key`,
  `counting_mode`, `current`, `prospective`, `soft_limit`, optional
  `hard_limit`, and `policy_path`.
  `update` wraps its normal array as `{updated, warnings}` and `create` as
  `{created, warnings}`; commands that already return an object add `warnings`
  to that object. The wrapper is never introduced below the soft threshold.
- Multi-target `update`/`--claim`, `close`, `reopen`, `defer`, and `undefer`
  commands evaluate the repository's final prospective state and commit all
  status changes in one transaction. Hard-limit and late validation failures
  roll back the entire repository-local batch; capacity-neutral swaps do not
  depend on request order.
- Routed commands transact each repository independently. There is no
  distributed transaction across repositories, so an earlier route may already
  be committed if a later route fails and cross-repository atomicity is
  intentionally not claimed.
- Omitting `workflow.capacity` preserves existing behavior exactly.
- Audited issue-specific exemptions (`br capacity exempt`, see
  [capacity](#capacity)) let a named issue enter a named capacity without
  consuming a slot; evidence then reports counted and exempt totals
  separately.
- Optional multi-agent admission scopes are configured under
  `workflow.capacity.scopes` (see below).
- Occupancy is observable without mutating anything: once any capacity is
  configured, `br stats --json` and `br coordination status --json` carry a
  `capacity` array (one row per repository capacity plus one per occupied
  scope partition) with `counted`, `aggregate_parents_excluded`, `exempt`,
  `soft_limit`, `hard_limit`, `remaining`, and a `state` of
  `healthy`/`soft-limit`/`at-hard`/`over-hard`; human `br stats` prints the
  matching CAPACITY/COUNTED/AGGREGATES/EXEMPT/SOFT/HARD/REMAINING/STATE
  table. The block is absent when no capacity is configured, keeping the
  legacy payload shapes byte-stable, and the snapshot never writes (lazy
  exemption expiry stays pending for the next enforcement observation).
  The complete GitHub #384 acceptance matrix lives in
  [GH384_ACCEPTANCE_MATRIX.md](GH384_ACCEPTANCE_MATRIX.md).

**Multi-agent admission scopes (`workflow.capacity.scopes`):**

Beyond the repository totals, capacity limits can partition occupancy by who
is doing the work:

```yaml
workflow:
  statuses: [open, in_progress, in_review, rework, closed]
  capacity:
    scopes:
      actor:
        statuses:
          in_progress:
            hard: 2
      harness:
        groups:
          active_work:
            statuses: [in_progress, in_review, rework]
            hard: 6
      subtree:
        statuses:
          in_progress:
            soft: 2
```

- Recognized scopes: `repository`, `actor`, `assignee`, `harness`,
  `session`, and `subtree`. Each scope carries its own `statuses`/`groups`
  limit tables; every applicable scope composes with (never replaces) the
  repository-level limits, and a transition must satisfy all of them inside
  the same admission transaction.
- Partition keys: `actor` uses the resolved CLI actor; `harness` uses the
  self-reported `--harness`/`BR_HARNESS` attribution; `session` uses the
  env-only `BR_SESSION` attribution; `assignee` uses the issue's prospective
  assignee; `subtree` uses the issue's root ancestor over parent-child
  edges. Every committed status transition records its admitting
  actor/agent/harness/session in the project-local `capacity_occupancy`
  table (never synced to JSONL, never written by import), and scoped counts
  are measured against those records.
- This is admission control for cooperating agent harnesses, not
  authentication or process supervision: attribution is self-reported, and
  a transition that carries no key for a scope is not subject to that
  scope's limits (`actor` always has a key; `assignee` skips unassigned
  transitions).
- Only partitions whose count would increase are checked, so departures,
  cross-partition handoffs, and same-key finish-and-claim swaps in one
  batch remain admissible at the cap. Active exemptions free their issue's
  slot in every scope measuring the same capacity.
- Scoped counting is plain per-issue occupancy: `counting.hierarchy` modes
  and `admission` rules remain repository-scope features. Scoped evidence
  reports `counting_mode: "all"`, carries the partition key in `scope_key`,
  and uses `workflow.capacity.scopes.<scope>...` policy paths; repository
  evidence keeps its pre-scope shape byte-for-byte (no `scope_key` field).

**Hierarchy-aware counting (`workflow.capacity.counting`):**

By default every matching issue counts. `counting.hierarchy` changes how
occupancy is measured so an aggregate parent and its executable child do not
each consume a slot. Only `parent-child` dependency edges participate;
`blocks` and `related` edges never affect counting.

```yaml
workflow:
  capacity:
    counting:
      hierarchy: leaf_work
    groups:
      active_work:
        statuses: [in_progress, in_review]
        hard: 8
```

| Mode | Behavior |
|------|----------|
| `all` | Every matching issue counts. The default; unchanged from earlier phases. |
| `leaf_work` | An issue does not count while a descendant is already counted in the same capacity. Active leaves count one, aggregate parents count zero, and a parent begins counting when its last active descendant leaves. |
| `roots` | Count active work streams by their highest matching ancestor: an issue counts only when no ancestor is active in the same capacity. |
| `weighted` | Sum explicit `counting.weights` over matching issues. |

For a group containing `in_progress` and `in_review`, an epic → parent →
{child A `in_progress`, child B `in_review`} tree consumes two `leaf_work`
slots, not four.

Weights are resolved per issue as: `counting.weights.issues.<id>`, then
`counting.weights.types.<type>` (case-insensitive), then
`counting.weights.default`, then `1`. A weight of `0` is the explicit,
visible way to declare that a parent represents no independent execution
beyond its children. Configuring `counting.weights` without
`hierarchy: weighted` is rejected while loading the policy rather than
silently ignored.

```yaml
workflow:
  capacity:
    counting:
      hierarchy: weighted
      weights:
        default: 1
        types:
          epic: 0
        issues:
          br-migration: 3
```

- Hierarchy counting runs inside the same `BEGIN IMMEDIATE` transaction as
  admission, so concurrent transitions cannot disagree about the tree.
- Each issue is counted at most once per capacity. Parent-child cycles from
  imported data are condensed into one component, so every active member of a
  cycle stays counted rather than cancelling out.
- Under `leaf_work` and `roots`, capacity evidence adds
  `aggregate_parents_excluded`: the number of active issues that did not count
  because a relative already covers their work stream. `counting_mode` reports
  the active mode. Under `all` both the field and the message text are
  unchanged from earlier phases.

**Derived rollup status:**

`br show --json` adds a `rollup` object to any issue that has local
parent-child children, without mutating the issue's own status:

```json
{"id":"br-epic","status":"open",
 "rollup":{"status":"in_progress","descendants":{"in_progress":1,"closed":2}}}
```

`rollup.status` is the furthest-along non-terminal descendant status —
ranked by position in `workflow.statuses` when configured, otherwise by a
built-in `draft < deferred < open < blocked < in_progress` ladder — or
`closed` when every descendant is terminal. `rollup.descendants` counts the
whole strict subtree by stored status. Issues without children omit the key
entirely, and the JSONL fallback show paths do not emit it.

**Structured acceptance criteria:**

When `acceptance_criteria` contains a markdown checklist, `br show --json`
(and the MCP `show_issue` tool) add `acceptance_items`: one object per
checklist item, in document order, with the 1-based `index` that
`br update --check-acceptance` / `--uncheck-acceptance` and the MCP
`update_issue` arguments `check_acceptance` / `uncheck_acceptance` /
`add_acceptance` accept:

```json
{"id":"br-feat","acceptance_criteria":"- [x] parser\n- [ ] docs",
 "acceptance_items":[{"index":1,"text":"parser","checked":true},
                     {"index":2,"text":"docs","checked":false}]}
```

Issues whose field has no checklist omit the key.

---

### scheduler

Rank ready work for agent swarms with explainable evidence.

```bash
br scheduler [OPTIONS]
br schedule [OPTIONS]   # alias
```

`scheduler` starts from the same ready-work definition as `ready`, then scores a
bounded candidate set with deterministic evidence terms for priority,
dependency impact, stale claims, fairness, and domain contention. JSON and TOON
output include `schema: "br.scheduler.v1"` plus a fallback policy so agents can
parse the result safely and preserve conservative ordering when evidence ties.
The `evidence.stale_claim` object uses the shared coordination policy with
`reservation_status: "no_snapshot"` because `scheduler` does not parse Agent
Mail snapshots. A stale assigned row can therefore recommend `inspect_mail`, but
it is not proof that the claim is abandoned; run `br coordination status` with
reservation evidence before reclaiming ownership.

**Options:**
| Option | Description |
|--------|-------------|
| `--limit <N>` | Maximum recommendations (0=unlimited; default: unlimited — every scored recommendation) |
| `--candidate-limit <N>` | Maximum ready candidates to score (default: 512, 0=unlimited) |
| `--stale-claim-hours <N>` | Non-negative claim age threshold for stale-claim evidence (default: 2) |
| `--format <FMT>` | Output format: text, json, toon |
| `--stats` | Show token savings stats when using TOON output |
| `--robot` | Machine-readable output |

**Examples:**
```bash
# Top swarm recommendations with evidence
br scheduler --json --limit 10

# Token-efficient parseable output
br scheduler --format toon --stats
```

---

### coordination status

Diagnose hidden `in_progress` claims without mutating ownership.

```bash
br coordination status [OPTIONS]
```

`coordination status` emits the `br.coordination.v1` evidence envelope used to
spot stale claims, missing Agent Mail evidence, and active reservation matches.
The command is read-only: it never calls Agent Mail directly and never changes
issue status or assignee.

**Options:**
| Option | Description |
|--------|-------------|
| `--owner-kind <KIND>` | Fallback ownership policy: swarm-agent, human, or unknown |
| `--comments <N>` | Latest comments to display per claim (default: 2); reservation checks inspect all comments |
| `--reservations <PATH>` | Offline Agent Mail reservation snapshot (JSON array, wrapper object, or JSONL) |
| `--agents <PATH>` | Offline Agent Mail agent snapshot (JSON array, wrapper object, or JSONL) |
| `--format <FMT>` | Output format: text, json, toon |
| `--stats` | Show token savings stats when using TOON output |
| `--robot` | Machine-readable output |

The status command defaults to `--owner-kind swarm-agent`. An explicit
`--owner-kind human` takes precedence over a matching name in the agent
snapshot; known human ownership is never converted into a swarm reclaim.

JSON/TOON claim rows include advisory fields:
`reclaim_allowed_by_policy`, `required_human_confirmation`,
`evidence_summary`, and `suggested_commands`. Suggested commands are emitted
only when the policy has enough evidence to propose the documented audit comment
and ownership transfer through `br coordination reclaim`. The single suggested
command records its audit comment before transferring the claim in the same
transaction. Fresh claims, active reservations, missing or invalid snapshots,
and human/unknown ownership do not emit reclaim commands.

When an agent snapshot matches the previous owner, quiet time starts at the
newer of its `last_active_ts` and the issue's `updated_at`. Recent owner activity
therefore blocks reclamation even if the issue itself has not changed. Duplicate
agent names retain the newest heartbeat regardless of snapshot row order.
Assessments expose optional `owner_last_active_at` and
`last_activity_age_minutes`; `updated_at` remains the original issue revision.

Empty or whitespace-only snapshot files are invalid. Use an explicit JSON `[]`
for a verified empty export. Blank agent names, blank reservation holders or
paths, and future reservation release timestamps cannot authorize reclamation.

**Examples:**
```bash
# Inspect current in-progress claims
br coordination status --json

# Queue-dry diagnosis: ready work may be hidden behind old claims
br ready --json
bv --robot-next
br list --status in_progress --json
br coordination status --json

# Use offline Agent Mail snapshots without requiring a live MCP service
br coordination status --reservations reservations.json --agents agents.jsonl --json

# Review advisory reclaim output before copying any suggested command
br coordination status --reservations reservations.json --agents agents.jsonl --json \
  | jq '.claims[] | {id: .issue.id, reclaim_allowed_by_policy, required_human_confirmation, suggested_commands}'
```

### coordination reclaim

Transfer an eligible abandoned swarm-agent claim to an explicit new actor,
recording the evidence and ownership change atomically.

```text
br coordination reclaim <ID> --expected-assignee <NAME> --if-unchanged <TIMESTAMP> --reservations <PATH> [OPTIONS]
```

**Options:**

| Option | Description |
|--------|-------------|
| `--expected-assignee <NAME>` | Exact previous assignee observed by `coordination status` |
| `--expected-workspace <PATH>` | Refuse before startup mutation if workspace discovery differs from the inspected directory; included in generated commands |
| `--if-unchanged <TIMESTAMP>` | Observed `assessment.updated_at` value in RFC3339 format |
| `--reservations <PATH>` | Required local reservation snapshot; read again when reclaiming |
| `--agents <PATH>` | Optional local agent snapshot; read again when reclaiming |
| `--owner-kind <KIND>` | Ownership policy from the advice: swarm-agent, human, or unknown (reclaim defaults to unknown) |
| `--actor <NAME>` | Explicit new owner and author of the reclaim audit comment |
| `--json` | Machine-readable result or structured refusal |

Use the command emitted by `coordination status` after reviewing its evidence.
It carries the observed assignee and timestamp, the snapshot paths and owner
policy, and an explicit actor. It binds the inspected workspace, database, JSONL,
and cache paths through `BEADS_DIR`, `BEADS_DB`, `BEADS_JSONL`, `BEADS_CACHE_DIR`,
and `--db`, and clears the historical `BD_DB`/`BD_DATABASE` overrides. The
`--expected-workspace` guard refuses changed or mixed workspace authority before
startup repair or import. Another working directory or inherited database setting
cannot redirect the handoff. For example, an advisory
for `bd-abc123` owned by `OldAgent` at the timestamp below has this shape:

```bash
BEADS_DIR='/work/project/.beads' \
BEADS_DB='/work/project/.beads/beads.db' \
BEADS_JSONL='/work/project/.beads/issues.jsonl' \
BEADS_CACHE_DIR='/work/project/.beads' BD_DB= BD_DATABASE= \
br coordination reclaim bd-abc123 \
  --expected-assignee=OldAgent \
  --expected-workspace '/work/project/.beads' \
  --if-unchanged '2026-11-04T00:00:00Z' \
  --reservations '/work/project/reservations.json' \
  --agents '/work/project/agents.jsonl' \
  --db '/work/project/.beads/beads.db' \
  --owner-kind swarm-agent \
  --actor="${AGENT_NAME:?Set AGENT_NAME to the reclaiming agent}" --json
```

The command rechecks the current claim and the supplied snapshots against the
same conservative eligibility rules. It requires an eligible claim status and
the same assignee and `updated_at` as the observation. On success it inserts the
reclaim audit comment first, then changes the assignee directly to the actor and
sets the issue `in_progress`. Both writes commit together; there is no unassigned
interval and no separate `comments add` or `update --claim` step.

Changed ownership, renewed activity, active reservations, invalid evidence,
human/unknown ownership, and repeated use of an old command are refusals. A
contention refusal identifies the current state and is not blindly retryable
(`retryable: false`): refresh the coordination evidence before deciding what to
do next. Normal `br update --claim` continues to refuse another actor's work.

`br` does not fetch live Agent Mail state or inspect panes. Refresh the snapshot
files and check the previous owner's session before running the handoff. An old
snapshot is not proof that a worker is inactive, and `--owner-kind swarm-agent`
must not be used to relabel known human-owned work.

---

### blocked

List blocked issues.

```bash
br blocked [OPTIONS]
```

Shows issues that are blocked by other open issues.

**Options:**
| Option | Description |
|--------|-------------|
| `--limit <N>` | Maximum results (default: 50, 0=unlimited) |
| `--detailed` | Include full blocker details in text output |
| `--wrap` | Wrap long lines instead of truncating in text output |
| `-t, --type <TYPE>` | Filter by type |
| `-p, --priority <N>` | Filter by priority |
| `-l, --label <LABEL>` | Filter by label |
| `--format <FMT>` | Output format: text, json, toon |
| `--stats` | Show token savings stats when using TOON output |
| `--robot` | Machine-readable output |

---

### search

Full-text search across issues.

```bash
br search <QUERY> [OPTIONS]
```

Supports all filter options from `list`. Unlike `list`/`ready` (which are
complete by default), `search` results are **capped at 50 by default**
(`--limit <N>`, `0`=unlimited) — a broad text query can match a large fraction
of the corpus, so a bounded, priority-ordered result set is the default. Text
and CSV output explicitly note when more matches exist; JSON/TOON reports
`limit`, `offset`, and `has_more`.

`--limit` bounds the rows **returned**, not the rows inspected. With the default
filters and ordering (`priority ASC, created_at DESC, id ASC`), the first page
uses one substring-matching scan to select issue IDs, then hydrates those rows.
It requests one extra match to determine `has_more`; a sparse query (an ID
fragment or a rare token) can require inspecting every visible issue. This
avoids the earlier repeated matching scans, but does not guarantee lower
elapsed time than `--limit 0`: sorting, row hydration, cache state, and the host
also affect latency.

**Closed issues are excluded by default** (tombstones always). When that
exclusion hides matches, text output ends with a trailing note
(`note: N closed match(es) hidden; rerun with --all to include them`), and
JSON/TOON output always uses the stable wrapper
`{"issues": [...], "hidden_closed_count": N, "limit": N, "offset": N,
"has_more": bool}`. The hidden count is zero when nothing was hidden or the
selected corpus already includes closed issues. Pass `--all` (or a terminal
`--status` such as `closed`) to include closed issues.

**Examples:**
```bash
# Search in all fields
br search "authentication"

# Search with filters
br search "bug" -t bug --assignee alice

# Leave out work that belongs to another workstation or team
br search "parser" --exclude-label subsystem-b
```

---

### count

Count issues with optional grouping.

```bash
br count [OPTIONS]
```

**Options:**
| Option | Description |
|--------|-------------|
| `--by <FIELD>` | Group by: status, type, priority, assignee, label |
| `--by-status` | Group by status |
| `--by-priority` | Group by priority |
| `--by-type` | Group by issue type |
| `--by-assignee` | Group by assignee |
| `--by-label` | Group by label |
| `--status <STATUS>` | Filter by status (repeatable or comma-separated) |
| `--type <TYPE>` | Filter by issue type (repeatable or comma-separated) |
| `--priority <PRIORITY>` | Filter by priority (repeatable or comma-separated) |
| `--assignee <NAME>` | Filter by assignee |
| `--unassigned` | Only include unassigned issues |
| `--include-closed` | Include closed issues; use `--status tombstone` for tombstones |
| `--include-templates` | Include template issues |
| `--title-contains <TEXT>` | Title contains substring |
| `--exclude-label <LABEL>` | Hide issues carrying this label (can repeat; any match hides) |

**Examples:**
```bash
# Total count
br count

# Count by status
br count --by status

# Count by assignee
br count --by assignee --json
```

---

### stale

List stale issues (not updated recently).

```bash
br stale [OPTIONS]
```

**Options:**
| Option | Description |
|--------|-------------|
| `--days <N>` | Issues not updated in N days (default: 30) |
| `--status <STATUS>` | Filter by status (repeatable or comma-separated) |

**Abandoned in-progress claims:**

`br ready` does not show `in_progress` issues. To audit hidden work, combine
`stale` with an explicit in-progress listing and inspect the claim evidence:

```bash
br stale --days 1 --json
br list --status in_progress --json
br show <id> --json
br comments list <id> --json
```

An `in_progress` issue is a reclaim candidate when `updated_at` is old, the
assignee or session metadata no longer points to an active worker, and recent
comments or Agent Mail reservations do not show live work. Default thresholds
are two hours for automated swarm claims and one business day for human or
unclear claims.

Use fresh Agent Mail snapshots to obtain a guarded handoff command:

```bash
br coordination status --reservations reservations.json --agents agents.jsonl --json \
  | jq '.claims[] | {id: .issue.id, reclaim_allowed_by_policy, required_human_confirmation, suggested_commands}'
```

Review the output, set `AGENT_NAME` to the new owner's identity, and run the
emitted [`coordination reclaim`](#coordination-reclaim) command. That command
records the audit comment and transfers the matching claim in one transaction.
Do not clear the assignee or requeue the issue to make `update --claim` succeed:
that would discard the ownership guard. Human or unclear claims still require
the owner or operator to resolve ownership explicitly.

---

## Organization Commands

### dep

Manage dependencies between issues.

```bash
br dep <COMMAND>
```

**Subcommands:**
| Command | Description |
|---------|-------------|
| `add <ISSUE> <DEPENDS_ON>` | Add dependency (ISSUE depends on DEPENDS_ON) |
| `remove <ISSUE> <DEPENDS_ON> [--type <TYPE>]` | Remove one dependency type; an omitted type requires a unique edge |
| `list <ISSUE>` | List dependencies of an issue |
| `tree <ISSUE>` | Show dependency tree |
| `cycles` | Detect dependency cycles |

**Dependency Types:**
- `blocks` (default) - Target blocks source
- `parent-child` - Hierarchical relationship
- `discovered-from` - Discovered during work on another issue
- `related` - Loosely related issues

**Examples:**
```bash
# Add blocking dependency
br dep add bd-123 bd-456  # bd-123 is blocked by bd-456

# Add with type
br dep add bd-123 bd-456 --type discovered-from

# Remove only the blocking relationship, preserving other types
br dep remove bd-123 bd-456 --type blocks

# Show tree
br dep tree bd-123

# Check for cycles
br dep cycles
```

Dependencies are identified by source, target, and type. For example, `blocks`
and `related` may coexist between the same pair and retain separate metadata
through JSONL export and import. Adding the same typed edge twice is a no-op.
`dep remove` without `--type` refuses an ambiguous pair without changing it.
Removal also accepts an exact existing custom type imported through JSONL;
that exact name takes precedence over aliases. MCP `manage_dependencies`
uses the optional `dep_type` field for the same selection, including in
`operations[]`. Omitting it defaults to `blocks` for add and requires a unique
edge for remove.

A cross-project target has the form `external:<project>:<capability>`, where
`<project>` is a key under `external_projects` (matched exactly: case, `-` and
`_` are part of the name) and the edge is satisfied once that project has a
closed issue labelled `provides:<capability>`. `dep add` still records a
target whose project is not configured, or that is not of that form, but it
warns that the edge cannot resolve: on stderr in text output, and in a
`warnings` array in `--json` output. A name that differs from a configured one
only in case or `-`/`_` gets a "did you mean" suggestion
([#531](https://github.com/Dicklesworthstone/beads_rust/issues/531)).

An issue reachable through more than one parent (a diamond) is listed under
every parent, but only its first occurrence expands the subtree beneath it.
Later occurrences are marked `(shown above)` in text output and carry
`"repeat": true` in `--json`. This keeps the output bounded by the size of the
dependency graph instead of by the number of distinct paths through it, which
is what made deep traversals of shared-dependency graphs explode
([#392](https://github.com/Dicklesworthstone/beads_rust/issues/392)).
`truncated` is unrelated and still means "children exist but `--max-depth`
stopped the walk".

**Cycle semantics
([#391](https://github.com/Dicklesworthstone/beads_rust/issues/391)):**

- Only *blocking* dependency types are cycle-checked when an edge is added:
  `blocks`, `conditional-blocks`, `waits-for`, and `parent-child`.
  `related`, `discovered-from`, and custom types are never cycle-checked,
  and `br dep cycles` uses the same blocking edge set, so an edge the add
  path accepted can never fail a cycle health check afterwards
  (`--blocking-only` is a compatible alias of the default).
- **Epic containment participates in blocking cycles, reversed:** depending
  on an epic means depending on its entire subtree, now and future, so the
  traversal walks parent → child containment edges. A consequence: once any
  issue's blocks-chain reaches an epic, no *descendant* of that epic may add
  a `blocks` edge back into that chain — the add is rejected as a cycle even
  though no `child → parent` edge exists. This is the intended
  "depend-on-epic = depend-on-all-descendants" rule; the rejection's cycle
  may traverse containment edges that the error path does not list. To
  express a loose association that must never gate work or trip cycle
  checks, use `-t related`.

---

### graph

Visualize the dependency graph for one issue or for all active connected
components.

```bash
br graph [OPTIONS] [ISSUE]
```

**Options:**
| Option | Description |
|--------|-------------|
| `--all` | Show graph for all open, in-progress, and blocked issues |
| `--compact` | Print one line per issue |
| `--dot` | Emit Graphviz DOT notation (e.g. `br graph bd-1 --dot \| dot -Tsvg > graph.svg`) |

---

### label

Manage labels on issues.

```bash
br label <COMMAND>
```

**Subcommands:**
| Command | Description |
|---------|-------------|
| `add [ISSUES]... --label <LABEL>` | Add a label to one or more issues |
| `remove [ISSUES]... --label <LABEL>` | Remove a label from one or more issues |
| `list [ID]` | List labels (optionally for specific issue) |
| `list-all` | List all unique labels with counts |
| `rename <OLD_NAME> <NEW_NAME>` | Rename a label across all issues |

---

### epic

Epic management commands.

```bash
br epic <COMMAND>
```

**Subcommands:**
| Command | Description |
|---------|-------------|
| `status [--eligible-only]` | Show epic status with child progress and eligibility |
| `close-eligible [--dry-run] [--transition-comment <TEXT>]` | Atomically close eligible epics; attach one fresh transition comment to each |

`epic status` and the eligible count in `stats` use the same dependency checks
as `br close`. Automatic closure requires at least one linked, non-template
child, all such children closed or tombstoned, and no open prerequisite.
For a blocked epic, `epic status --json` names the issues in `close_blockers`.
An open dotted ID detached from its parent is advisory. The dry run lists such
IDs in `unlinked_dot_children` when present. Childless epics can be closed
explicitly with `br close <id>`.

Use `epic close-eligible --dry-run` to check the selected batch against the
workspace's close policy, workflow transitions and capacity limits. A close-policy
refusal marks every preview row ineligible because the batch is atomic. A workflow
or capacity refusal returns the same error as the write.

---

### comments

Manage comments on issues.

Persistent revision metadata uses database schema 21. For an existing schema-20
database, review `br doctor migrate-schema plan --json`, then apply the returned
token with `br doctor migrate-schema apply --plan-token <TOKEN> --json` before
ordinary commands can open it. Finish any pending synchronization with the
matching previous binary before migration; existing recovery receipts are not
rewritten to claim compatibility. The reviewed migration adds a nullable column and preserves
existing comment IDs, text, authors, timestamps, and sequence reservations.

```bash
br comments <COMMAND>
```

**Subcommands:**
| Command | Description |
|---------|-------------|
| `add <ID> [TEXT]...` | Add a comment |
| `list <ID>` | List comments |
| `edit <ID> <COMMENT_ID> [TEXT]...` | Replace an active comment's text, preserving its identity and original author |
| `redact <ID> <COMMENT_ID>` | Remove the text permanently from the current record, retaining a visible marker |
| `delete <ID> <COMMENT_ID>` | Logically delete the comment, retaining a text-free synchronization marker |

**Options:**
| Option | Description |
|--------|-------------|
| `--wrap` | Wrap long comment lines when listing |
| `add -f, --file <PATH>` | Read comment text from file |
| `add --author <NAME>` | Override the default author |
| `add --message <TEXT>` | Comment text as an alternative flag |
| `list --wrap` | Wrap long comment lines |
| `--include-deleted`, `list --include-deleted` | Include logically deleted comments in the list |
| `edit -f, --file <PATH>` | Read replacement text from a file; use `-` for standard input |
| `edit -m, --message <TEXT>` | Replacement text as an alternative to positional text |
| `edit/redact/delete --if-revision <HEAD>` | Refuse if the stored comment's revision head differs from the supplied value |
| `edit/redact/delete --force` | Explicitly override the original-author check; does not bypass revision or privacy guards |

List output includes the numeric comment ID. It is local to the current database;
use the ID shown on the machine where the mutation runs. `--json` also exposes
`revision.identity`, the portable identity, and `revision.head`, the value for
an optimistic concurrency check. Legacy comments acquire revision metadata
deterministically when reconciled or first modified.

```bash
br comments list br-abc123 --json
br --actor alice comments edit br-abc123 7 --message "Corrected operational summary"
br --actor alice comments edit br-abc123 7 --file corrected-comment.txt --if-revision <HEAD>
br --actor alice comments redact br-abc123 7
br --actor maintainer comments delete br-abc123 7 --force
br comments list br-abc123 --include-deleted --json
```

The resolved actor must match the comment's original author unless `--force`
is supplied. A mutation preserves that original author and creation time and
records the modifying actor, time, revision, and any ownership override in the
audit. Actors are self-reported through the existing actor configuration and
`--actor`; this is an ownership guard, not authenticated access control.

Redaction leaves `[redacted]` in human-readable output. Deletion hides the
comment from ordinary comment lists; `--include-deleted` shows `[deleted]`.
Both keep an empty `text` value and revision metadata in JSONL so another
machine cannot restore an older body by importing it. A redacted or deleted
comment cannot become active again; add a new comment if replacement text is
needed. Deletion can follow redaction. Repeating the same operation is a no-op.
Privacy removal also works on comments whose parent issue is tombstoned.

Synchronization follows comment ancestry independently of issue timestamps.
Sequential edits converge; divergent active edits refuse synchronization with
a content-free conflict. Redaction wins over every active revision, and deletion
wins over redaction, including with `--force-db` or `--force-jsonl`. Preserve
both source snapshots when resolving concurrent edits. Do not strip or fabricate
revision metadata to choose a winner. An explicit redaction or deletion of the
known comment resolves a privacy incident across those branches; a new comment
can hold the reviewed replacement. All participating machines must use a version
that understands comment revisions.

Imports also refuse ambiguous legacy aliases that could restore removed text
after an older client changed an issue ID without preserving comment identity.
Keep both source snapshots for reviewed reconciliation; `--force` cannot supply
the missing provenance.

Audit events retain IDs, actors, times, and revision references without copying
old or new bodies. Current portable history checkpoints also remove legacy
`commented` event payloads, including a retained previous checkpoint. **Changing
current records does not erase existing Git commits, clones, backups, recovery
files, or SQLite/WAL remnants.** Existing Git history must be handled separately
if it already contains sensitive text. See [comment revision safety](SYNC_SAFETY.md#comment-revisions-and-privacy).

---

## Workflow Commands

### defer / undefer

Defer or undefer issues.

```bash
br defer <IDS>... [OPTIONS]
br undefer <IDS>... [OPTIONS]
```

**Options:**
| Option | Description |
|--------|-------------|
| `--until <DATE>` | Defer until date |
| `--transition-comment <TEXT>` | Add a fresh comment atomically with each status transition |
| `--robot` | Machine-readable output |

**Scheduled ("not before this date") work:**

`defer_until` is a *time gate*, not just a companion to the `deferred` status.
`br ready` excludes every issue whose `defer_until` is in the future — including
a plain `open` one — so a bead can be scheduled without a daemon, a calendar, or
a status change:

```bash
# Real, open work that no agent should pick up before September 11th.
br create "Weekly dependency audit" -t task -p 2 --defer 2026-09-11

# Same gate applied (or moved, or cleared with an empty string) later.
br update <id> --defer 2026-09-11
br update <id> --defer ''
```

Semantics of a future `defer_until` on an **open** issue:

- **`br ready` hides it** exactly as a blocking dependency would, and so do
  `br scheduler` and the MCP ready resource, which share the ready query.
- **`br list --status open` still shows it** — it is real, open work — and
  `br show --format text --no-color` prints the date plus how long the gate has
  left (`Deferred until: 2026-09-11 (gate opens in 7 days)`). A partial day count
  is labeled `over N days`; less than 24 hours reads `under a day`. The countdown
  describes this time gate, without promising that other readiness rules pass.
- **`br ready --include-deferred` bypasses the time gate** when a caller wants
  the gated backlog too. Dependencies and the other readiness filters still apply.
- **`defer_until` is a first-class field** in `--json`/`--format toon` output
  and in the JSONL export, so the schedule travels with the repo and agents can
  read it directly.
- **No transition is needed to clear the time gate when the date arrives.** It
  is compared at query time. The issue appears in `br ready` only if its status
  belongs to the configured ready group and it also passes dependency, pinned,
  template, ephemeral, and other readiness filters.
- **Date parsing** accepts RFC3339 (`2026-09-11T09:00:00Z`), a bare
  `YYYY-MM-DD` (09:00 local time), and relative forms (`+1w`, `tomorrow`).

A recurring task is therefore one epic holding a batch of children, each with
its own `--defer` a week apart. `br defer <id> --until <date>` remains the
stronger form: it sets the same gate **and** moves the issue to the `deferred`
status. With the default ready group (`open`), that status keeps it out of
`br ready` even after the date elapses until `br undefer` runs. Projects can
configure a different ready status group.

---

### orphans

List orphan issues (referenced in commits but still open).

```bash
br orphans [OPTIONS]
```

**Options:**
| Option | Description |
|--------|-------------|
| `--details` | Show detailed commit information |
| `--fix` | Prompt to fix orphans |
| `--robot` | Machine-readable output |

---

### query (saved queries)

Manage saved queries.

```bash
br query <COMMAND>
```

**Subcommands:**
| Command | Description |
|---------|-------------|
| `save <NAME> [FILTERS...]` | Save the current list-style filter set as a named query |
| `run <NAME> [FILTERS...]` | Run a saved query, merging any additional filters from the CLI |
| `list` | List saved queries |
| `delete <NAME>` | Delete a saved query |

`query save` and `query run` use the same filter flags as `br list`; there is
no free-form query string argument.

---

### gate

Record and inspect workflow gate results (issue #312, layer 2). Gates are
conditions a project can require before a status transition is allowed, defined
in `.beads/policy.yaml` under `workflow.gates` as a map of `"from -> to"`
transitions to required gate conditions. Enforcement happens at the
close/transition chokepoint: a move into a gated state is rejected until every
required gate passes. Gate history is preserved in the portable
`issues.history.jsonl` companion; ordinary issue JSONL alone does not contain
these records. Report authorization and transition checks run in the same
storage transaction as their respective mutations.

```bash
br gate report <ID> --gate <NAME> --provider <NAME> --status pass|fail [OPTIONS]
br gate list <ID> [OPTIONS]
```

**Subcommands:**
| Command | Description |
|---------|-------------|
| `report <ID> --gate <NAME> --provider <NAME> --status pass\|fail [--to <STATUS>]` | Append a transition-scoped gate result (external systems / reviewers report here) |
| `list <ID>` | List recorded gate results and the computed required-gate status for the issue's next transitions |

**`report` options:**
| Option | Description |
|--------|-------------|
| `--gate <NAME>` | Gate name (e.g. `ci_green`, `security_sign_off`, `min_reviewers`) |
| `--provider <NAME>` | Declared provider (e.g. `ci`, `security`, `reviewer:alice`); protected gates require an authorized actor-to-provider binding |
| `--status <pass\|fail>` | Result status |
| `--to <STATUS>` | Target transition; optional only when exactly one configured target requires this gate |
| `--note <TEXT>` | Optional free-form note recorded with the result |
| `--override-failure <HISTORY_ID>` | Explicitly supersede a protected gate's failure; must name the latest record for this gate and exact transition attempt, and requires `--status pass` plus policy authorization |
| `--override-reason <TEXT>` | Non-empty rationale preserved with an override; requires `--override-failure` |
| `--actor <NAME>` | Declared reporting actor, stored as `recorded_by` (global option) |
| `--robot` | Machine-readable JSON output |

**`list` options:**
| Option | Description |
|--------|-------------|
| `--robot` | Machine-readable JSON output |

A re-report appends to immutable history. For a gate without an entry in
`workflow.gate_policies`, the latest result from each `(gate, provider)` in the
exact `(issue, source, target, status revision)` scope is effective, preserving
the existing behavior. Leaving and later re-entering the source status creates
a new revision, so an earlier review pass cannot authorize the new attempt.
Legacy pre-v15 unscoped results remain audit-visible but never satisfy a
transition. Without a reporter policy, the built-in `min_reviewers` gate counts
distinct passing reviewer providers (provider name `reviewer`, or namespaced
`reviewer:<who>` / `reviewer-<who>`). Example policy:

```yaml
workflow:
  strict: true
  required_fields:
    "draft -> in_planning":
      - acceptance_criteria_present
      - transition_comment
    "in_planning -> in_implementation":
      - prerequisites_complete
      - acceptance_criteria_present
      - transition_comment
    in_review:
      - transition_comment
    "in_progress -> in_review":
      - acceptance_criteria
      - transition_comment
  gates:
    "in_review -> closed":
      require_all:
        - ci_green
        - min_reviewers: 1
      require_if:
        - label: security-sensitive
          gate: security_sign_off
        - priority: [0, 1]
          gate: security_sign_off
```

#### Independent verification using declared actors

Add a `workflow.gate_policies` entry for each gate that needs reporter
restrictions. Its presence enables actor-to-provider binding and prevents an
ordinary PASS from replacing a FAIL in the same transition attempt. A configured
gate policy requires `workflow.strict: true`. Gates without such an entry retain
their existing behavior.

When reporter restrictions are configured, every `workflow.gates` key must be
one nonempty `from -> to` transition. Duplicate transitions after trimming and
case normalization are rejected, and endpoints must belong to
`workflow.statuses` when that vocabulary is configured. These checks prevent a
misspelled or shadowed rule from silently omitting a protected gate.

The audit fields use database schema 20. An existing schema-19 workspace requires
the explicit reviewed migration: inspect `br doctor migrate-schema plan --json`,
then use its apply token or `br doctor migrate-schema heal` after reviewing the
preservation and downgrade guidance. Ordinary commands do not automatically
upgrade the database, and generic `doctor --repair` refuses to reconstruct a
readable schema-19 database from issue JSONL. Migration preserves old records
with unknown assignment snapshots; it does not manufacture past verification
attribution.

```yaml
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
      allowed_reporters: [verifier-b, review-lead]
      forbid_self_approval: true
      provider_reporters:
        review-service: [verifier-b, review-lead]
      override_reporters: [review-lead]
```

| Setting | Enforced behavior |
|---------|-------------------|
| `allowed_reporters` | Only these declared actors may report. Absent permits any actor subject to the other restrictions; an explicit empty list permits none. |
| `forbid_self_approval: true` | A PASS cannot authorize closure when its actor matches the assignee recorded with the report, the current assignee, or an assignee being set by the same transition. FAIL remains available to authorized reporters. |
| `provider_reporters` | Maps a provider name to its permitted declared actors. An unmapped provider must equal the actor. Naming another actor's provider does not grant that actor's authority. |
| `override_reporters` | Actors allowed to explicitly override a failure. Defaults to none. Ordinary reporter authorization, provider binding, and the self-approval restriction still apply. |

Names are trimmed and compared without ASCII case distinctions. The current
policy is applied when reporting and again when a transition is evaluated;
removing authorization can invalidate old approvals without erasing their
history. A protected `min_reviewers` threshold counts distinct authorized
declared actors on that gate, so multiple provider aliases for one actor cannot
supply multiple independent approvals. Distinct authorized actors reporting
through the same mapped service each count once. Matching `min_reviewers`
requirements take the highest threshold regardless of declaration order; the
bare protected gate name means one reviewer.

**Identity boundary:** `--actor`, actor configuration, and the `$USER` fallback
are declarations. They are not authenticated identities, signatures, or proof
that separate people or processes performed the checks. Report/list structured
output labels this provenance as `identity_kind: "declared"`; `recorded_by`
records the resolved declaration. Use a trusted controller to bind those
declarations to authenticated principals if that stronger guarantee is needed.
Anyone able to choose another actor, modify policy, or directly modify the
database remains outside this local enforcement boundary.

For the policy above, the verifier can record a result through its mapped
provider:

```bash
br gate report br-abc123 --gate independent_validation --provider review-service \
  --status fail --to closed --actor verifier-b --json
br gate list br-abc123 --json
```

A FAIL stays effective across every provider for that gate in this exact
source/target/status-revision scope. Another PASS, including one from the
original verifier, cannot silently clear it. Either take a permitted rework
transition and collect a fresh result after returning, or have an authorized
override reporter inspect the history and explicitly supersede the failure:

```bash
# Replace 42 with the latest history ID for this gate and transition attempt.
br gate report br-abc123 --gate independent_validation --provider review-service \
  --status pass --to closed --actor review-lead \
  --override-failure 42 --override-reason "Reviewed false negative with verifier-b" --json
```

The history-ID check is atomic with the report: a concurrent report makes an
override prepared from older evidence stale and it is refused. Refusal adds no
verdict and does not change the current projection. A successful override adds a
new PASS with its actor and `override_reason`; the FAIL and every earlier report
remain in history and in the portable companion. A failure invalidates all
earlier approvals for that attempt. An override contributes only its own
reporter's approval; additional reviewers must report again to meet a larger
threshold. New records also retain
`assignee_at_report`; a missing legacy assignment snapshot cannot prove
independence when self-approval is forbidden, so collect a fresh report.

**Conflicting verification from another clone.** If two clones report different
results for the same issue revision, importing the companion must not leave a
local PASS effective while silently discarding a peer's FAIL. Beads retains the
local verdict history and records the incoming gate branch separately as a
`workflow_gate_history_conflict` audit event. The receipt preserves the source
issue anchor, original gate rows and their referenced status events, including
declared actors, assignee snapshots, notes and override reasons. It describes an
audit conflict; it is not a new verdict attributed to a verifier.

`br gate list --json` exposes these receipts in `history_conflicts`, with an
`active` flag, affected transition/gate scopes and the preserved evidence.
Affected protected gates report `satisfied: false` and identify the conflict in
`history_conflict_ids`. A matching active conflict blocks a new PASS and closure
inside the storage transaction, including when automatic import is disabled.
Authorized FAIL reports remain recordable. Gates without a reporter policy keep
their existing evaluation behavior.

Protected CLI mutations with automatic import enabled and protected MCP
mutations inspect matching companion evidence before making the change, even
when `issues.jsonl` itself is unchanged. This also imports a later FAIL that
extends the local history without a conflict. Explicit `--no-auto-import` and
`--allow-stale` retain their existing choice to use local state; neither flag
removes an already recorded conflict. An explicit export preserves conflicting
gate evidence already present in the companion before replacing that file.

Complete a permitted rework transition, return to review and obtain fresh
independent approval to proceed. An ordinary `--override-failure` cannot settle
the ordering of two divergent histories: a peer's override may have been
prepared without seeing the local failure. Rework supersedes the conflict for
the new status revision and keeps its evidence in the audit. Reimporting the
same branch does not create duplicate receipts or reactivate a conflict already
superseded by rework. Later exports and imports carry the receipts, including
the incoming branch's original evidence.

This restriction applies once a clone has observed conflicting evidence. Beads
does not coordinate simultaneous offline clones or establish that an imported
actor declaration was authenticated. A clone cannot enforce a verdict it has
not received.

`--bypass-policy` is a separate whole-policy escape hatch. Set top-level
`allow_bypass: false`, as above, when closure must require these gates. If bypass
is enabled, an explicit close bypass with its reason can still bypass them and
is audited as a bypass, not as a successful independent verification.

For an issue type that needs an additional route, add exact edges under
`class_transitions`. The global graph remains in effect for every type:

```yaml
workflow:
  strict: true
  statuses: [draft, planned, open, in_progress, review, closed]
  transitions:
    initial: [draft]
    draft: [planned]
    planned: [open]
    open: [in_progress, draft]
    in_progress: [review]
    review: [closed]
  class_transitions:
    - issue_type: bug
      from: draft
      to: open
  required_fields:
    open: [acceptance_criteria_present, transition_comment]
```

This lets a bug move from `draft` directly to `open`. Tasks and unconfigured
types still go through `planned`. A class edge adds permission for that exact
move; required fields, fresh transition comments, gates, and capacity still
apply. Omitting `class_transitions` preserves the global routes. With
`strict: false`, route and status enforcement remains advisory.

For triage/follow-up creation that must skip the global `initial` status, use
`entry_routes`. An entry route is deliberately narrower than a class edge:
the new issue must carry both the configured label and at least one
parent/dependency that resolves to an existing local issue. Neither half is
sufficient by itself, and an `external:` dependency does not count as tracked
provenance.

```yaml
workflow:
  strict: true
  statuses: [draft, in_planning, open, closed]
  transitions:
    initial: [draft]
    draft: [in_planning]
    in_planning: [open]
  entry_routes:
    - {label: bug, to: in_planning}
    - {label: follow-up, to: open}
```

For example, this may enter `in_planning` directly because the label matches
and the dependency anchors the new issue to an existing bead:

```bash
br create 'Parser regression' --status in_planning --labels bug \
  --deps discovered-from:br-abc
```

The same command without `--labels bug`, without the existing relation, with
only an external relation, or with a target status not named by the matching
route is refused by the ordinary `initial` policy. Entry routes are
case-insensitive for labels/statuses, reject duplicate label/target pairs, and
must target a declared status when strict status validation is active. They are
additive exceptions for normal CLI creation; importing historical issues does
not reinterpret their initial admission through these routes.

`issue_type` matches the parsed type stored on the issue, case-insensitively;
it introduces no additional issue field. An update that changes both type and
status uses the new type, and a refused repository-local batch leaves every
member unchanged. Selectors and wildcards are not supported in class rules.
Rules require a nonempty global transitions graph, reject duplicate triples
and unknown properties, and, when strict status validation is active, must
name declared statuses. `initial` and `any` are reserved global source keys.

```bash
br create 'Repair the parser' --type bug --status draft
br update br-abc --status open \
  --acceptance-criteria '- [ ] Handle the malformed input' \
  --transition-comment 'Ready to implement'
```

MCP `update_issue` uses the same class rules and reloads policy per operation.
MCP `create_issue` starts in `open`, so a policy permitting only initial `draft`
refuses that creation; use CLI creation with `--status draft`. MCP `updates`
arrays retain ordered, per-item results and partial-success behavior.

`required_fields` accepts exact `"from -> to"` keys and bare target-status
keys; matching rules compose. `acceptance_criteria_present` requires a nonempty
prospective field value, accepting prose and unfinished checklists without
changing their items. `acceptance_criteria` additionally rejects any unchecked
Markdown checklist item. If both requirements match, completion is still
required. Both reject absent, empty, and whitespace-only criteria.
`prerequisites_complete` evaluates the separate `prerequisites` field: it must
contain at least one Markdown checklist item, and every item must be checked.
Missing, empty, whitespace-only, prose-only, and unfinished prerequisite
values fail. `acceptance_checklist_complete` applies the same rule to the
acceptance criteria, so a close can require at least one checked box per
case: missing criteria, prose and unchecked boxes fail. `due_at` requires a due date on the prospective issue, so a
waiting status can require a return date: `br update ID --status waiting
--due +2d` satisfies it in one update. Completing prerequisites does not complete or modify acceptance
criteria, and prerequisite text never creates dependency edges. The rule uses
the value submitted with the transition, so an old completed value cannot
authorize a request that clears it or replaces it with unfinished work.
`--force` permits an explicitly requested text replacement but cannot bypass
these policy requirements.
`transition_comment` must be a new non-empty comment carried by the same
request; old comments are intentionally ignored. Validation and comment/status
mutation share one transaction, and a failed item rolls back the entire
repository-local batch. Supply comments with `update`, `close`, `defer`, and
`undefer` via `--transition-comment`; `reopen --reason` and
`epic close-eligible --transition-comment` use the same atomic path.

For example, a prepared issue may enter implementation while its delivery
criteria remain unfinished:

```bash
br update br-abc --status in_implementation \
  --prerequisites '- [x] Access approved' \
  --acceptance-criteria '- [ ] Deliver feature' \
  --transition-comment 'Preparation complete'
```

`br show` displays distinct Prerequisites and Acceptance Criteria sections;
JSON and TOON retain the original field strings. MCP `create_issue` and
`update_issue` accept `prerequisites` and `acceptance_criteria` whole-field
values. In MCP updates, `null` clears either field, destructive replacements
require `force: true`, and whole-field `acceptance_criteria` conflicts with
`check_acceptance`, `uncheck_acceptance`, and `add_acceptance`. In-place
acceptance item edits retain their existing behavior. The MCP server reloads
workflow policy before each operation and enforces the same prospective
requirements as the CLI.

---

### capacity

Audited issue-specific capacity exemptions (GitHub #384 phase 4). A
long-lived external blocker may legitimately remain in a limited status;
an exemption lets that one issue occupy one named capacity without
consuming a slot, while staying visible in queue metrics. Exemption records
are project-local metadata (like gate results) and are not synced through
JSONL.

```bash
br capacity exempt <ID> --status <NAME>|--group <NAME> --provider <P> --reason <TEXT> [--expires <WHEN>]
br capacity renew <ID> --status <NAME>|--group <NAME> --provider <P> [--expires <WHEN>] [--reason <TEXT>]
br capacity revoke <ID> --status <NAME>|--group <NAME> --provider <P> [--reason <TEXT>]
br capacity exemptions [<ID>] [--history]
```

**Subcommands:**
| Command | Description |
|---------|-------------|
| `exempt <ID>` | Grant an exemption: one issue, one named capacity. Requires an authorized `--provider` and a non-empty `--reason`. |
| `renew <ID>` | Extend an active exemption's expiry. Expired or ended exemptions cannot be renewed — grant a new one so the audit trail shows the gap. |
| `revoke <ID>` | Withdraw an active exemption. Deliberately not provider-gated so cleanup stays possible after policy edits; provider and actor are still recorded. |
| `exemptions [<ID>]` | List exemption state (`active`, `expired`, `revoked`, `left_status`) and, with `--history`, the append-only audit trail. |

**Common options:**
| Option | Description |
|--------|-------------|
| `--status <NAME>` | The named status capacity (a status with a configured limit, or one observed by an admission rule) |
| `--group <NAME>` | The named capacity group from `workflow.capacity.groups` |
| `--provider <NAME>` | Approving provider; grants/renewals require it to be listed in policy |
| `--reason <TEXT>` | Rationale recorded with the action (mandatory for grants) |
| `--expires <WHEN>` | Expiry: RFC3339, `YYYY-MM-DD`, or relative (`+7d`) |
| `--robot` | Machine-readable JSON output |

Authorization lives in `.beads/policy.yaml`:

```yaml
workflow:
  statuses: [open, in_progress, blocked, closed]
  capacity:
    statuses:
      blocked:
        hard: 12
    exemptions:
      providers: [operator]     # empty/absent disables granting entirely
      require_expiry: true      # optional: every grant must carry an expiry
      max_ttl_seconds: 1209600  # optional: cap the expiry horizon
```

Semantics:

- An active, authorized exemption removes its issue from the named
  capacity's counted total everywhere that capacity is measured — its own
  limit and any admission rule observing the same status or group. Evidence
  and warnings then carry a separate `exempt` total alongside
  `current`/`prospective` (and `aggregate_parents_excluded` under hierarchy
  counting, where an exempted issue still suppresses its ancestors, so an
  exemption can only lower a count, never raise one).
- Leaving the applicable status set ends the exemption in the same
  transaction, with an audited `left_status` record; re-entry needs a new
  grant.
- Expired exemptions count again immediately; the audited `expire` record
  is written by the first committed observation.
- Removing a provider from `exemptions.providers` withdraws the effect of
  every exemption it granted without rewriting audit history; re-listing
  the provider restores them.
- Ordinary labels can never grant an exemption, and grant/renew/revoke/
  expire actions all land in the append-only `capacity_exemption_history`
  audit table.

---

## Sync & Config

### sync

Synchronize SQLite and JSONL, stage selected issues, or verify an export pair.

```bash
br sync [OPTIONS]
```

**SAFETY GUARANTEES:**
- DB/JSONL synchronization runs independently of Git. `--stage` and `--check`
  use local Git plumbing on explicit request. You make the commit yourself.
- DB/JSONL writes default to the selected workspace's `.beads/`.
- Publishes JSONL/base/manifest files with checked temporary-file replacement;
  database mutations use transactions and operation-specific rollback guards
- Safety guards prevent accidental data loss
- `--status` does not probe Git; its stable `git_export` compatibility object
  reports `available: false`, `reason: "not_probed"`, and
  `diagnostic_command: "br vcs-status --json"`

**Modes (exactly one required):**
| Option | Description |
|--------|-------------|
| `--flush-only` | Export database to JSONL |
| `--stage <ID>...` | Stage the named issues and their portable history as one Git index update |
| `--check [REV]` | Verify the export pair in the Git index (default) or at a Git revision |
| `--import-only` | Import JSONL into database |
| `--merge` | Three-way merge `.beads/beads.base.jsonl`, SQLite, and JSONL |
| `--reconcile` | Additively reconcile JSONL into the database (lossless, previewable) |
| `--status` | Show sync status (read-only) |
| `--witness` | Compute a deterministic read-only JSONL integrity witness |
| `--reconcile-additive` | Plan a lossless exact-ID JSONL-to-SQLite reconciliation (read-only by default) |
| `--migrate-source-repo-path` | Reconcile DB/JSONL rows and plan canonical `source_repo_path` normalization (read-only by default) |

**Options:**
| Option | Description |
|--------|-------------|
| `-f, --force` | Override safety guards (use with caution) |
| `--force-db` | With `--merge`, resolve conflicts by keeping the local SQLite version |
| `--force-jsonl` | With `--merge`, resolve conflicts by keeping the JSONL version |
| `--base <PATH>` | With `--merge`, use this file as the common ancestor instead of `.beads/beads.base.jsonl` (read-only; outside `.beads/` needs `--allow-external-jsonl`) |
| `--base <REV>` | With `--stage`, compose the pair from this Git revision plus the selected working records. The default base is the index. |
| `--allow-external-jsonl` | Allow JSONL path outside `.beads/` |
| `--manifest` | Write manifest file with export summary |
| `--error-policy <POLICY>` | Export error handling: strict, best-effort, partial, required-core |
| `--orphans <MODE>` | Orphan handling: strict, resurrect, skip, allow |
| `--rename-prefix` | During import, rewrite mismatched issue-ID prefixes into the configured default prefix, preserving the id remainder |
| `--skip-invalid-records` | With plain additive `--import-only`, explicitly salvage valid JSONL records while preserving and reporting every rejected source line |
| `--rebuild` | During import, rebuild SQLite from JSONL and remove DB entries absent from JSONL |
| `--dry-run` | With `--reconcile`, preview the plan without any mutation |
| `--apply` | Apply a reviewed `--reconcile-additive` or `--migrate-source-repo-path` plan |
| `--expect-plan-sha256 <SHA256>` | Required with `--apply`; must equal the exact reviewed dry-run token |
| `--resolve-source-id <ISSUE_ID>` | Explicitly choose the allowed non-lifecycle JSONL scalar fields for one reviewed shared-ID conflict when JSONL is not older; repeat per ID |
| `--robot` | Machine-readable output |

**Selective exports in a shared working tree**

Run `br sync --flush-only` to make pending SQLite changes available in the
working export. `br sync --stage br-abc br-def` copies the named issue rows
and their history from the working pair into the staged pair. Other issue IDs
retain their versions from the index. Additional invocations can stage more
IDs. With `--base HEAD`, all unselected IDs instead come from the named
revision, replacing any previously staged versions in the export pair.

If both export paths are absent from the base, staging can seed a pair with
the selected IDs. A partially missing pair, unknown ID, stale anchor, or
checksum failure stops staging. Both paths are published together. The
working exports and unrelated staged paths remain available for other work.

Run `br sync --check` to validate the resulting index before committing. Run
`br sync --check HEAD` to validate a committed pair. Both check issue ordering,
unique IDs, history checksums, and correspondence between history anchors and
issue rows. Use `git diff --cached` to review everything already staged, then
`git commit` to commit the index. Sessions sharing an index should take turns
staging, reviewing and committing. The atomic index update ends when
`--stage` returns, so another session can change the index before the commit.

**Merge semantics:**
- `--merge` compares the local SQLite database and the current JSONL file against `.beads/beads.base.jsonl`, the workspace's last local export. That anchor is not proof that the JSONL ever contained the export, so a row missing from the JSONL is kept, and a differing JSONL row whose timestamp does not advance past the anchor and the local copy is reported as `AmbiguousBase`.
- `--base <PATH>` supplies the real common ancestor instead, for example the tracker file at `git merge-base HEAD MERGE_HEAD` written to a file (br reads it and never runs git). The ordinary three-way rules then apply: a row the ancestor holds but the JSONL lacks was deleted there, and a change made only in the JSONL is taken. The merge result still replaces `.beads/beads.base.jsonl`, and the supplied file is never written. A missing file is an error.
- Without an explicit conflict policy, semantic conflicts stop the command. This covers both-modified, delete-vs-modify, and convergent same-ID creation conflicts.
- `--force-db` keeps local SQLite changes for conflicts, `--force-jsonl` keeps JSONL changes for conflicts, and `--force` chooses the side with the newer timestamp.
- `--force-db`, `--force-jsonl`, and `--force` are mutually exclusive for `--merge`.

**Reconcile semantics:**
- `--reconcile` classifies every JSONL row against full issue state — never the cached content hash — so it repairs the "false equal" state where `br sync --status` reports synchronized while the JSONL holds rows the database never imported.
- Classification is timestamp-newer-wins with tombstone protection: JSONL-only rows are created, strictly newer JSONL rows update in place, and everything else is skipped. Deletion is structurally impossible in this mode.
- When `.beads/policy.yaml` enforces `workflow.transitions`, a newer row whose status no sequence of permitted transitions reaches from the local status (a reopen under `closed: []`, for example) keeps the local row and marks it for a flush. The receipt counts it as `skipped_workflow` and lists it in `workflow_kept_ids`. `--import-only` applies the same rule and reports such rows as `workflow_refused`; automatic import refuses them with `SYNC_CONFLICT`. See [SYNC_SAFETY.md](SYNC_SAFETY.md#branch-changes-and-pending-local-work).
- Apply runs in one write transaction bound to plan-time witnesses (JSONL content hash + stat, event-table shape). Any divergence between plan and apply rolls the whole transaction back.
- Audit events are never created, modified, or deleted; the apply transaction verifies the events table is byte-stable and aborts otherwise.
- Existing dependencies, labels, comments, dirty markers, and tombstones survive unless superseded by an applied row. Database-only issues are never touched; they (and skipped rows whose local copy still diverges) mark the database for a future flush.
- No JSONL, base snapshot, manifest, or history writes ever happen; the same transaction repairs the stored content hash and stat witness so the staleness short-circuit becomes truthful again.
- `--dry-run` is read-only: no write transaction, no metadata/cache/dirty changes, no file writes of any kind.
- Both modes emit a versioned receipt (`br.sync.reconcile.v1` — see `br schema all`, key `SyncReconcileReceipt`) with source/target witnesses, created/updated/skipped/deleted counts (deleted is always 0), bounded id previews, relation counts, and before/after event counts.
- `--force`, `--rename-prefix`, and `--orphans` are rejected with `--reconcile`; dangling dependency references are cleaned only from rows the reconcile itself wrote.

**Rebuild semantics:**
- `--rebuild` is valid only with explicit import mode: `br sync --import-only --rebuild`.
- JSONL is authoritative. After import, entries present only in SQLite are removed; deletion tombstones are preserved when applicable.
- `--rebuild` is rejected with every non-import mode, including `--flush-only`, `--merge`, `--status`, and `--witness`.
- Recovery artifacts are preserved under `.beads/.br_recovery/` when br has to move aside a damaged SQLite family before rebuilding.
- Automatic recovery refuses with `SYNC_CONFLICT` (exit 6) before replacement if reads of local tombstones, dirty issues, or their relationships reveal preservation failures, or if the original database cannot be opened. It names the failed reads, current database path, and retained recovery directory. Inspect with `br doctor`; `br doctor --repair` is the explicit best-effort repair path and reports `dirty_preservation_warnings` in JSON. See [Automatic recovery stops on preservation failures](SYNC_SAFETY.md#automatic-recovery-stops-on-preservation-failures).
- If open-time recovery rebuilt the database before a semantic import flag such as `--rename-prefix` could apply, br prints a rerun command that includes the needed flags.

**Prefix rename semantics (`--rename-prefix`):**
- Without `--rebuild`, prefix renaming never authorizes replacement of an existing unreadable database. Startup refuses with `SYNC_CONFLICT` (exit 6) and preserves the database and JSONL source. A genuinely missing database can be initialized only when no data-bearing or unreadable orphaned WAL or rollback journal needs preservation.
- Only the prefix segment is replaced; the id remainder (descriptive slug and hash) is preserved: `oldp-cargo-license-spdx-ay8` becomes `newp-cargo-license-spdx-ay8`.
- A doubled prefix collapses exactly once, never recursively: `oldp-oldp-central-build-inputs-3un` becomes `newp-central-build-inputs-3un`.
- If the preserved id would collide with an existing id (or the old id has no separable prefix), that issue falls back to a freshly generated id and the receipt marks it with `fallback` (`regenerated-on-collision` or `regenerated-unparseable-id`).
- Each renamed issue's old id is stashed in its `external_ref` when that field was empty.
- The import output reports every rewrite as a `prefix_renames` list of `{old_id, new_id, fallback?}` entries (text and `--json`/`--robot`); use it to fix up external references. The field is omitted from JSON when no rename happened.
- Without `--force`, the import short-circuits (skipping the rename) when the JSONL content hash is unchanged since the last import; and a following `br sync --flush-only` needs `--force` to write the renamed ids back to the JSONL.

**Malformed-record salvage (`--skip-invalid-records`):**
- This is an explicit recovery operation and is valid only with `--import-only`; normal import remains fail-closed on every invalid record.
- Salvage is additive. It rejects `--force`, `--rebuild`, and `--rename-prefix` so a malformed source row cannot authorize deletion or ID rewriting.
- An existing unreadable database causes `SYNC_CONFLICT` (exit 6) before source cleanup or database replacement. Salvage may initialize a genuinely missing database only after the same orphaned WAL/journal preservation check; accepting valid JSONL survivors does not prove preservation of existing database-only records.
- Merge-conflict markers are never skipped. Resolve `<<<<<<<` / `=======` / `>>>>>>>` regions before salvage.
- br validates each nonblank line as a complete issue record, rejects invalid or duplicate records, and refuses to publish an empty survivor set.
- Before replacing the tracked JSONL, br stores the exact original bytes in a protected `.beads/.br_history/*pre-salvage*.jsonl` backup with target metadata. Automatic age/count rotation excludes protected backups; an explicit history-prune command can still remove them.
- The cleaned generation is staged, revalidated, conditionally published under the JSONL-family write authority, and then imported from the exact published snapshot.
- Valid database rows absent from the survivor generation are preserved. br records their count in `database_records_requiring_export`, sets `needs_flush`, and directs the operator to review them and run `br sync --merge` to restore the canonical JSONL. A plain `br sync --flush-only` refuses, because the imported JSONL omitted those rows.
- Text output names every rejected line up to the normal human witness limit. `--json`/`--robot` emits the complete `salvage` receipt, including source/recovered digests, all line/error entries, the exact backup path, publication atomicity, preserved-record count, and whether `needs_flush` was armed.

**Additive reconciliation semantics:**
- `br sync --reconcile-additive --robot` is the default dry-run. It opens the current database read-only, compares exact issue IDs, and emits a hash-bound `br.sync.additive-reconciliation.v3` receipt plus a `plan_sha256` review token. Version 3 also binds the complete indexed JSONL row-receipt table in the database prestate and expected poststate.
- The planner preserves SQLite-only issues, audit events, close metadata, gate-result history, runtime config, and every unmodified relation row. It never performs content-hash identity merges, physical deletes, JSONL writes, base-snapshot writes, or merge-note writes.
- JSONL-only IDs are created. For a shared ID, only an `open`/`in_progress` to `closed` transition whose scalar diff is limited to `status`, `updated_at`, `closed_at`, and `close_reason` is accepted automatically. Other drift is a conflict. Exact-ID `--resolve-source-id` is limited to the documented non-lifecycle scalar whitelist and is rejected when JSONL is older than SQLite.
- Explicit resolution never authorizes relation drift, tombstone resurrection, live-to-tombstone conversion, external-reference collision, orphan dependencies, or a newly introduced blocking cycle. Superfluous, duplicate, blank, and unknown resolution IDs are rejected.
- Comment IDs are storage-local surrogates. Every comment on a newly created issue is deterministically allocated from the next contiguous database-owned range and witnessed without changing issue ownership, author, text, or timestamp.
- `--apply` requires `--expect-plan-sha256`, re-resolves the terminal workspace and configured database, acquires that workspace's writer lock, re-plans, and compares the complete plan to the reviewed token before mutation. Source drift, database or raw-storage drift, resolution-set drift, event drift, child-table drift, count drift, schema/sequence drift, health-gate failure, or cache-projection mismatch rolls the transaction back.
- Stale or missing `issues.content_hash` values are explicit token-bound repairs. They never alter issue timestamps, relations, dirty tracking, or audit events, and a second plan must be a true no-op.
- The receipt distinguishes distinct conflicted issues from total conflict observations; includes complete ID/diff/remap manifests and their SHA-256 digests; and reports pre-existing, projected, and newly introduced blocking-cycle components.

**Portable source path migration (`--migrate-source-repo-path`):**
- The default invocation emits a `br.sync.source-repo-path-migration.v1` dry-run receipt. It reconciles JSONL-only and newer shared rows without deleting SQLite-only rows, preserves tombstones, and fails closed on equal-timestamp semantic drift.
- Every surviving row's database `source_repo_path` is planned for the canonical current workspace directory, and legacy `source_repo_path` values are stripped from the JSONL, which never carries the machine-local field. The portable `source_repo` display name is preserved rather than replaced by a machine-specific path.
- Apply requires the exact `plan_sha256` and uses the durable DB/JSONL/base publication saga. If interrupted after the database transaction or JSONL publication, the next migration or merge invocation resumes the pending receipt before starting new work.
- Migration does not probe Git. Its receipt reports `vcs_status: "not_probed"`; run `br vcs-status --json` separately when staged/worktree state must be reviewed.

**Examples:**
```bash
# Export to JSONL explicitly; useful as a final check before committing .beads/
br sync --flush-only

# Import from JSONL
br sync --import-only

# Recover valid rows from a historical JSONL containing malformed records
br sync --import-only --skip-invalid-records --json

# Merge DB and JSONL after both changed
br sync --merge

# Resolve semantic merge conflicts explicitly
br sync --merge --force-db
br sync --merge --force-jsonl
br sync --merge --force

# Rebuild SQLite from authoritative JSONL
br sync --import-only --rebuild

# Rebuild while rewriting imported IDs to the configured prefix
br sync --import-only --rebuild --rename-prefix

# Preview an additive reconcile (read-only), then apply it
br sync --reconcile --dry-run --json
br sync --reconcile --json
# Inspect a lossless additive recovery plan
br sync --reconcile-additive --robot > /tmp/additive-plan.json

# If a scalar conflict is intentionally source-authoritative, re-plan with the
# exact ID. Repeat the flag for each independently reviewed conflict.
br sync --reconcile-additive \
  --resolve-source-id bd-example \
  --robot > /tmp/additive-plan.json

# Apply only the exact conflict-free plan that was reviewed.
br sync --reconcile-additive \
  --resolve-source-id bd-example \
  --apply \
  --expect-plan-sha256 "$(jq -r .plan_sha256 /tmp/additive-plan.json)" \
  --robot

# Reconcile both stores and normalize machine-specific source paths
path_plan="$(br sync --migrate-source-repo-path --robot)"
path_plan_sha256="$(printf '%s\n' "$path_plan" | jq -r .plan_sha256)"
br sync --migrate-source-repo-path \
  --apply --expect-plan-sha256 "$path_plan_sha256" --robot

# Check sync status
br sync --status

# Explicitly inspect the JSONL export's Git visibility
br vcs-status --json
```

`br sync --status` also runs a cheap DB↔JSONL **coverage probe**: the
exportable DB issue count (tombstones included, ephemerals/wisps excluded)
is compared against the JSONL's unique id count. When the byte/hash signals
say "current" but the sets differ — e.g. stored metadata lies about a
partial or lost import — the status reports **coverage drift** instead of
"In sync" (JSON: `coverage: {db_exportable_issues, jsonl_unique_ids}` and
`coverage_drift: true`) and points at `br sync --reconcile --dry-run`
(lossless) or `br sync --import-only --rebuild` (JSONL-authoritative).
The `--import-only` stored-hash shortcut applies the same invariant and
falls through to a real additive import instead of skipping.

```bash

# Export with verbose logging
br sync --flush-only -v
```

---

### vcs-status

Explicitly inspect Git visibility for the configured JSONL export, or inventory
tracked local database and recovery files. This is a separate, user-requested
diagnostic capability. Ordinary database/JSONL synchronization operates independently of Git.

```bash
br vcs-status [--jsonl PATH] [--allow-external-jsonl] [--timeout-ms MILLISECONDS] [--json|--robot]
br vcs-status --runtime-files [--timeout-ms MILLISECONDS] [--json|--robot]
```

The machine-readable `br.vcs-export-status.v2` record reports:

- `observation_atomic: false`, because its exact evidence is collected by
  sequential probes rather than a transactional Git snapshot;
- repository `object_format` (`sha1` or `sha256`);
- exact HEAD and stage-zero index identities (`mode`, `object_type`, and
  `object_id`), plus explicit unmerged stages;
- `index_clean`, computed from exact HEAD/index mode and object identity;
- `worktree_state`: `clean`, `modified`, `deleted`, `untracked`, `ignored`,
  `unmerged`, `comparison_unavailable`, or `absent`;
- optional `worktree_clean`, which is omitted rather than guessed when an
  exact comparison is unavailable;
- a stable `worktree_comparison_reason` for unsupported index flags/modes,
  configured content transforms, unmerged indexes, or changed file identity;
- filter-free `worktree_raw_git_blob_hash` and `worktree_raw_sha256`, computed
  in-process from one securely opened immutable JSONL snapshot.

Repository and index evidence remains available when only the worktree
comparison is unavailable. Top-level unavailable results are reserved for
repository/probe failures and carry stable reasons such as `git_unavailable`,
`not_git_repository`, `path_unavailable`, `probe_timed_out`,
`probe_output_limit`, or `probe_failed`.

The command uses one shared execution budget across observation phases. It redirects stdout and
stderr to separate anonymous temporary files and polls each file against a
fixed limit. The probe clock starts before secure source capture. Capture,
Git subprocesses, capture reads, and in-process blob hashing check the shared
deadline between bounded operations; an individual filesystem read cannot
itself be preempted. On timeout or runner failure, br terminates and reaps the
direct child before returning; mandatory cleanup may extend past the probe
budget. This preserves distinct `probe_timed_out` and `probe_output_limit`
results without waiting for pipe EOF from a descendant that only inherited an
output descriptor.

Prompts, optional locks, hooks, fsmonitor, untracked-cache writes, paging, lazy
object fetches, and inherited Git redirections are disabled, and pathspecs are
literal. Fixed-key config probes intentionally observe effective
system/global/common/worktree settings and honor the caller's
`GIT_CONFIG_SYSTEM`/`GIT_CONFIG_GLOBAL`/`GIT_CONFIG_NOSYSTEM` read-location
overrides, so they see the same configuration files the caller's own `git`
would read; any configured content transform makes
the comparison unavailable without exposing its path. The command also
inspects repository-local attributes before comparing raw worktree bytes and
never executes clean/process filters or text conversions. Its sequential
HEAD/index/config/worktree observations are explicitly non-atomic. The selected
Git executable is nevertheless trusted: this diagnostic is not a process
sandbox and does not promise to terminate arbitrary daemonized descendants. External
paths require `--allow-external-jsonl` before the leaf is opened and are
reported only as a SHA-256 descriptor; raw external paths and Git stderr are
not emitted.

```bash
# Inspect the configured .beads/issues.jsonl
br vcs-status
br vcs-status --json

# Inspect an explicitly authorized external JSONL without exposing its path
br vcs-status \
  --jsonl /private/export/issues.jsonl \
  --allow-external-jsonl \
  --json
```

#### Tracked database and recovery files

`br vcs-status --runtime-files --json` inspects the Git index beneath the
selected workspace metadata directory. It reports tracked databases, WAL and
journal state, durability certificates, namespace and migration state, retained
recovery evidence, local history, and writer coordination files. Ordinary JSONL
exports, configuration, and documentation are excluded from the findings.

This mode does not open database or JSONL contents, so a malformed database or
missing export does not prevent the inventory. Tracked files appear even when
their working-tree copy is missing. Unmerged index stages are counted once per
path. The scan uses the existing shared deadline and 32 KiB limit per output
stream, and is confined to the selected metadata directory. A configured
database outside that directory does not widen the scan. `--runtime-files`
conflicts with `--jsonl` and `--allow-external-jsonl`.

The audit also checks indexed ancestors of the selected directory and configured
database. A tracked file, symlink, or submodule hiding that scope produces
`scope_crosses_tracked_non_directory` with no inventory. Reading those ancestors
can require listing the metadata directory's top-level repository subtree;
that wider listing uses the same output cap and can make the scan unavailable.

The separate `br.vcs-runtime-status.v1` receipt includes:

- `available`, `reason`, and the requested timeout and observed duration;
- `path_scope: "workspace_metadata"` and `metadata_path`;
- `index_only: true` and `observation_atomic: false`;
- `tracked_count` and `files`, whose `path` values are relative to the metadata
  directory and whose `kind` identifies the runtime or evidence family;
- `automatic_remediation_available: false`.

An unavailable scan omits both `tracked_count` and `files`. Missing Git,
timeouts, oversized output, malformed records, and unsupported path encodings
must be handled as unknown inventory, not as zero findings. Findings and
unavailable probes are informational diagnostic results; valid invocations
return success. Workspace or argument validation errors still return errors.
`br schema vcs-status --format json` describes both VCS receipt types, and
`br schema commands --format json` includes this explicit mode.

Ignore rules protect untracked paths from ordinary staging; they do not remove
files already present in the Git index. Git checkout operations can replace or
remove tracked runtime files. A zero index count is not proof that HEAD,
pending commits, another clone, or an external database is safe. The diagnostic
does not untrack files or repair this cross-clone hazard. Before publishing a
commit that removes runtime files from tracking, coordinate preservation of
each clone's own complete database and evidence family; an untracking commit
can otherwise delete another clone's clean sidecars on its next pull.

For an operator audit that also checks HEAD, staged untracking, an already-local
incoming commit, or several worktrees, use the separate
[tracked-runtime auditor](reliability/TRACKED_RUNTIME_AUDIT.md). Its findings and
exit codes are distinct from this informational current-index diagnostic.

---

### config

Configuration management.

```bash
br config <COMMAND>
```

**Subcommands:**
| Command | Description |
|---------|-------------|
| `list [--project | --user]` | List available config options |
| `get <KEY>` | Get a specific config value |
| `set <KEY=VALUE>` or `set <KEY> <VALUE>` | Set a config value |
| `delete <KEY>` | Delete a config value; `unset` is an alias |
| `edit` | Open the user config file in `$EDITOR` |
| `path` | Show config file paths |

**Examples:**
```bash
# List all config
br config list

# Get specific value
br config get id.prefix

# Set value
br config set id.prefix=myproj
br config set id.prefix myproj

# Edit in editor
br config edit
```

---

## Agent Integration

### capabilities

Describe br's machine-readable command contracts, safety guarantees, supported
output formats, exit-code categories, and environment variables.

```bash
br capabilities [OPTIONS]
```

Use this as the first discovery call in automation:

```bash
br capabilities --format json
br capabilities --format json --command "create"
br capabilities --format json --command "comments add"
br capabilities --format json --command "dep add"
br capabilities --format json --command "query save"
br capabilities --format json --command "update"
```

**Options:**
| Option | Description |
|--------|-------------|
| `--command <COMMAND_PATH>` | Include detailed metadata for one command path, e.g. `create` or `comments add` |
| `--format <FMT>` | Output format: text, json, toon |
| `--stats` | Show token savings stats when using TOON output |

JSON and TOON output include `contract_version`,
`recommended_entrypoints`, `features`, `commands`, `global_flags`,
`exit_codes`, `env_vars`, and `safety`. When `--command` is supplied, output
also includes `command_detail` with canonical path, aliases, subcommands,
positionals, options, defaults, possible values, examples, command-specific
safety notes, and workspace/safety contract metadata.

---

### robot-docs

Print concise in-tool documentation for automation agents.

```bash
br robot-docs guide [OPTIONS]
```

Text mode prints a short handbook under 80 lines. JSON and TOON modes wrap the
same guide with `contract_version`, `line_count`, and canonical commands.

**Options:**
| Option | Description |
|--------|-------------|
| `--format <FMT>` | Output format: text, json, toon |
| `--stats` | Show token savings stats when using TOON output |

**Example:**

```bash
br robot-docs guide
br robot-docs guide --format json
```

---

### serve

Start an MCP (Model Context Protocol) server on stdio.

```bash
br serve [OPTIONS]
```

`serve` is only available in binaries built with the optional `mcp` feature:

```bash
cargo build --release --features mcp
cargo install --git https://github.com/Dicklesworthstone/beads_rust.git beads_rust --locked --features mcp
```

**Options:**

| Option | Description |
|--------|-------------|
| `--actor <NAME>` | Actor name recorded for mutations (default: `mcp`) |

**Transport:** stdio. An MCP client launches `br serve`; `br` does not open a
network listener.

**Tools:** `list_issues`, `show_issue`, `create_issue`, `update_issue`,
`close_issue`, `manage_dependencies`, `project_overview`.

**Resources:** `beads://project/info`, `beads://issue/{id}`,
`beads://schema`, `beads://labels`, `beads://issues/ready`,
`beads://issues/blocked`, `beads://issues/in_progress`,
`beads://coordination/status`, `beads://issues/deferred`,
`beads://issues/bottlenecks`, `beads://graph/health`,
`beads://events/recent`.

**Prompts:** `triage`, `status_report`, `plan_next_work`, `polish_backlog`.

**Safety:** MCP mutations use the same local storage, audit trail, `.write.lock`,
and JSONL auto-flush behavior as CLI mutations. The server never runs git and
does not synchronize repositories. `beads://coordination/status` is read-only
and does not call Agent Mail; use `br coordination status --reservations
<PATH> --agents <PATH> --json` when reservation evidence is required.

**Example MCP client entry:**

```json
{
  "mcpServers": {
    "br": {
      "command": "br",
      "args": ["serve", "--actor", "codex"],
      "env": {
        "RUST_LOG": "error"
      }
    }
  }
}
```

Use `serve` when an MCP-native agent benefits from tool/resource discovery and
structured recovery hints. Use `br --json ...` when a shell pipeline or `jq`
script is simpler.

---

## Diagnostics & Info

### agents

Manage the Beads workflow section in an `AGENTS.md` file.

```bash
br agents [OPTIONS]
```

**Options:**
| Option | Description |
|--------|-------------|
| `--add` | Add beads workflow instructions to `AGENTS.md` |
| `--remove` | Remove beads workflow instructions from `AGENTS.md` |
| `--update` | Update beads workflow instructions to the latest version |
| `--check` | Check status only (default behavior) |
| `--dry-run` | Preview changes without modifying files |
| `-f, --force` | Skip confirmation prompts |

---

### stats / status

Show project statistics.

```bash
br stats [OPTIONS]
br status [OPTIONS]  # alias
```

**Options:**
| Option | Description |
|--------|-------------|
| `--by-type` | Show breakdown by issue type |
| `--by-priority` | Show breakdown by priority |
| `--by-assignee` | Show breakdown by assignee |
| `--by-label` | Show breakdown by label |
| `--activity` | Include recent activity stats explicitly |
| `--no-activity` | Skip recent activity stats |
| `--activity-hours <HOURS>` | Activity window in hours (default: 24) |
| `--format <FMT>` | Output format: text, json, toon |
| `--stats` | Show token savings stats when using TOON output |
| `--robot` | Machine-readable output |

---

### doctor

Run diagnostics and optionally repair issues.

```bash
br doctor [OPTIONS]
```

Checks database integrity, schema compatibility, and configuration.

**Options:**
| Option | Description |
|--------|-------------|
| `--repair` | Attempt to repair detected issues by rebuilding DB from JSONL |
| `--allow-repeated-repair` | Allow another JSONL rebuild after inspecting prior failed recovery evidence; does not waive preservation verification |
| `--selftest` | Run this binary through a full issue lifecycle in a throwaway workspace and print a `br.doctor.selftest.v1` receipt (platform, filesystem probe, engine, per-step timings). Never touches the current workspace; exit 0 when every step passed, 1 otherwise |
| `--selftest-dir <DIR>` | With `--selftest`, create the throwaway workspace under `DIR` (probe a specific filesystem such as a WSL2 DrvFS mount) |
| `--keep` | With `--selftest`, keep the throwaway workspace for inspection |
| `--bundle <OUT.tar.gz>` | Write the incident-evidence archive (`br.doctor.bundle.v1`): doctor/health/sync/where captures with exit codes, `.beads/` listings, database-family hashes, the `metadata` and `sqlite_master` tables and recent events (read-only), redacted `metadata.json`/`config.yaml`; e-mail addresses are replaced with `<redacted-email>`; never overwrites an existing file; `--json` prints the member list. Member table: `docs/reliability/HEALTH_CONTRACT.md` |
| `--include-db` | With `--bundle`, attach `beads.db`/`-wal`/`-shm`/`-journal` bytes under `db/` |
| `--include-jsonl` | With `--bundle`, attach `issues.jsonl` (redacted) |
| `--bundle-events <N>` | With `--bundle`, how many of the newest audit events to include (default 200) |

`br doctor --json` and `br info --json` both carry an `engine` block: engine
name and version (from `Cargo.lock` at build time), the sidecars present
beside `beads.db`, the shared opener lease and whether it is held, and any
`.br_recovery/` artifacts. `br doctor explain <finding-id|check-name>` expands
one finding with its registry entry, a live observation, fixers, and next
commands; `br doctor explain --list` enumerates the finding ids.

Doctor observations and previews use private database snapshots. `doctor`,
`doctor --quick`, `doctor --repair --dry-run`, and
`doctor --repair-indexes --dry-run` do not acquire source writer locks or run
writable probes. A repair preview reports findings and filtered candidate
repairs; actual execution still performs each repair's authority and safety
checks. A missing database remains missing during a preview.

#### Recovering dependency-unblocked work

`br doctor unblock` previews the existing `stale_blocked` diagnostic against
the current database and dependency graph. It does not change status by default:

```bash
br doctor unblock --dry-run --json
br doctor unblock br-example --authorize br-example --dry-run --json
# After reviewing that preview, repeat its actor and options with its token:
br doctor unblock br-example --authorize br-example \
  --apply --expect '<plan_token from the preview>' --json
```

| Option | Meaning |
|--------|---------|
| `[IDS...]` | Restrict inspection to exact issue IDs; no IDs scans blocked records |
| `--dry-run` | Explicit non-mutating preview; also the default |
| `--authorize <ID>` | Approve one ambiguous/manual block for recovery; repeat for each exact ID |
| `--to-status <STATUS>` | Choose `open` or a custom actionable status in `workflow.status_groups.ready` |
| `--apply --expect <TOKEN>` | Apply the unchanged reviewed plan in one transaction |
| `--agent-name`, `--harness`, `--model` | Audit attribution, also read from `BR_AGENT_NAME`, `BR_HARNESS`, and `BR_MODEL`; harness and `BR_SESSION` retain their capacity scopes |

A completed dependency does not prove that an issue's `blocked` status was
caused only by dependencies. Older records, imported records without evidence,
and records with a manual or external hold remain unchanged unless their exact
IDs are authorized. `--authorize` never overrides a live blocker, parent-child
gate, future deferral, pin, template/wisp exclusion, another actor's assignment,
or workflow policy. Repair recomputes these gates from the current database,
including missing local targets and unresolved external dependencies inherited
through parents; an incomplete dependency cannot be authorized away. Issues
without forward blocking edges or a current dependency-only declaration are
outside this repair's scope. Proven inherited-parent and epic-child waits can
be recovered after their gates disappear.

The dependency diagnostic uses `workflow.status_groups.ready`, including custom
statuses. A `blocked` status explicitly included in that group is not stale,
and the repair leaves it unchanged even when its exact ID is authorized.

For future work, declare dependency-only intent when setting the block:

```bash
br update br-example --status blocked --blocked-by-dependencies
```

This declaration requires a real transition from an actionable status and live
dependency or parent-child gates. Its local audit evidence is bound to the
resulting issue revision and relations. When a local close, tombstone,
dependency removal, or parent change clears the final gate, the same storage
transaction automatically restores eligible work to a ready status. Multiple
blockers, inherited gates and unfinished epic children continue to protect the
dependent until all of them are satisfied.

Automatic release prefers the recorded previous ready status when the current
workflow permits it. Otherwise, exactly one permitted actionable ready status
must exist. It never assigns claimed, deferred, draft, pinned or terminal
statuses. Ambiguous destinations, another actor's assignment, unresolved
external prerequisites, required fields, workflow gates and capacity refusals
leave the dependent blocked. The source completion can still succeed; the
guarded repair explains and rechecks the remaining restriction.

Automatic releases retain the command's audit identity and harness/session
capacity scopes across every mutation, including parent-only updates and
multi-issue batches. `dep remove` and `delete` read `BR_AGENT_NAME`, `BR_HARNESS`,
`BR_MODEL` and `BR_SESSION` for this purpose. Their JSON/TOON results include
`capacity_warnings` when a release reaches a soft limit; `update` and `close`
retain their existing `warnings` receipts. Human-readable output also reports
these warnings. A hard limit preserves the dependent's blocked status while
allowing the dependency removal or deletion itself to complete.

Subsequent manual edits, including reasserting `blocked`, invalidate the
declaration. Removing some existing gates preserves the declaration for the
remaining gates; introducing new gates does not silently renew it. An explicit
status requested in the same command takes precedence over automatic release.
Missing evidence after an import or database rebuild is treated as ambiguous.
A plain `--status blocked` continues to make no dependency-only declaration.

The JSON preview includes `plan_token`, `candidates`, `planned_ids`,
`skipped_ids`, and `capacity_warnings`. Each candidate names its eligibility,
provenance and reason. The token binds the workspace, selected inputs, actor,
attribution, options, policy and database state. Apply repeats the checks under
database and JSONL write authority and revalidates the witness inside the same
transaction as the status changes. A stale token refuses the whole application;
rerun the preview instead of retrying the old token. Workflow transitions,
required fields, scoped gates and capacity rules remain enforced. Ownership is
preserved.

The receipt reports exact `changed` and `skipped` IDs. Status transitions,
comments, audit events, dirty markers and blocked-cache invalidation commit or
roll back together. JSONL export follows that commit: `export_status: pending`
and `export_error` mean the database repair succeeded but publication failed;
resolve the export error and run `br sync --flush-only`. `disabled` respects
`--no-auto-flush`, and `pending_shutdown` preserves committed changes for the
next flush after interruption. `maintenance_error` with
`export_status: pending_maintenance` means the primary transaction committed,
but connection or cache maintenance failed. The command retains the exact
change receipt, skips export and exits nonzero; inspect and repair storage
before flushing, without replaying the committed repair. Capacity warnings
remain present in the committed receipt. Preview never imports JSONL or repairs
storage; unimported JSONL changes must be synchronized before reviewing a plan.
This initial repair requires database mode.

Older blocked records and completions imported from another workspace can
still need the reviewed repair. A `supersedes` relation or custom `superseded`
status does not itself make a blocker terminal; closing it with a superseded
reason does. `close --suggest-next` uses the configured ready-status group and
the same readiness exclusions as `br ready`. The dedicated repair is discoverable through
`br doctor explain dep.fully_unblocked_open`; it does not run as part of generic
`doctor --repair` or restore raw database files through `doctor undo`.


#### JSONL rebuild verification

`br doctor --repair --json` distinguishes completing a database rebuild from
verifying the resulting state:

| Field | Meaning after a JSONL rebuild |
|-------|--------------------------------|
| `repaired` | The database was rebuilt; this alone is not a verification verdict |
| `database_verified` | Post-rebuild database checks passed, allowing documented benign recovery artifacts and preserved dirty-issue divergence |
| `preservation_verified` | No dirty-state or DB-only history preservation failures were reported, including unresolved evidence from earlier attempts |
| `verified`, `ok` | Both independent verification conditions passed |
| `dirty_preservation_warnings` | Unflushed rows, tombstones, or relationships whose preservation could not be established |
| `history_preservation_warnings` | DB-only history that could not be snapshotted or restored |
| `preserved_tombstones`, `preserved_dirty_issues`, `preserved_dirty_issue_ids` | Confirmed restorations; an error can leave committed rows whose restoration could not be fully verified |
| `recovery_failure_marker` | Confirmed verification evidence path, or `null` when verified or marker persistence could not be confirmed |
| `recovery_failure_marker_error` | Marker-persistence error, or `null` when no such error occurred |
| `code`, `exit_code` | The outcome name and matching process exit status |

A healthy replacement with incomplete preservation returns one JSON document
with this outcome (additional counts, checks, warnings and backup details are
also included):

```json
{
  "repaired": true,
  "database_verified": true,
  "preservation_verified": false,
  "verified": false,
  "ok": false,
  "code": "fix_partial",
  "exit_code": 2,
  "recovery_audit": {"outcome": "verification_failed"}
}
```

A fully verified rebuild exits **0** (`healthy`) and records audit outcome
`verified`. A rebuild with failed database checks or incomplete preservation
exits **2** (`fix_partial`), records `verification_failed`, and writes a
`.verification-failed.json` marker with the warning lists. If marker persistence
cannot be confirmed, the full partial result still includes the warnings,
confirmed counts, and backup paths, and the audit keeps `verification_failed`.
`recovery_failure_marker` is then `null` and `recovery_failure_marker_error`
explains the failure. This does not establish whether a marker file exists,
since a persistence error can occur after the file write. This partial-result
envelope is complete; no second error document is appended to stdout.

Restoration and reference-cleanup errors after replacement also produce a
partial result with retained evidence. Counts describe confirmed completed
work; zero after a reported error does not prove that no rows were changed.
The `post_repair` workspace health, its reliability audit and any written failure
marker report incomplete preservation as `unsafe`, even when the independent
database checks pass.

Unresolved preservation markers remain visible as `db.recovery_preservation`
on subsequent inspections, even when the current database is healthy. Repair
refuses before applying further fixes with **4** (`refused_unsafe`) by default.
The refusal identifies the retained `recovery_failure_marker`.

`--allow-repeated-repair` permits another attempt after inspecting the evidence.
When retained preservation evidence is the only error finding, the retry returns
a partial result without applying fixes or rebuilding: `repaired: false`,
`verified: false`, `preservation_verified: false`, and exit **2** (`fix_partial`).
It keeps the existing marker and recovery files. If other damage requires
repair, the repeat flag permits remediation, but even successful local fixes or
a healthy replacement cannot verify previously unpreserved changes. The result
remains partial while the original preservation failure is unresolved.

Neither retries nor aged-artifact quarantine silently clear this evidence.
A missing database with no data-bearing sidecars still supports verified
recovery from valid JSONL. Lossless restoration also continues to verify when
restored local changes await a later `br sync --flush-only`.
`--repair --no-db` refuses unresolved preservation evidence even with the repeat
flag; it cannot verify the database while skipping database consistency checks.
See [synchronization safety](SYNC_SAFETY.md#automatic-recovery-stops-on-preservation-failures)
for preservation limits and retained-file recovery.

#### Reviewed schema migration

If read-only planning fails because legacy WAL-index state requires engine
recovery, run the explicit admission recovery first:

```bash
br doctor migrate-schema recover --json
```

`recover` requires exclusive database-family write authority and a sole-opener
lease. It preserves and verifies every known engine sidecar in a private backup,
rehearses the engine's existing-only writable open on a separate copy, and
requires unchanged main database, WAL and journal bytes before touching the
live family. The live open is bound to a retained database identity and must
produce the same complete logical witness as the rehearsal. Recovery never
changes the schema or imports JSONL. Success reports `backup_path`; failure
reports the stage and retained pre-state location. All rehearsal and failure
artifacts remain available. Run `plan` again after successful recovery; `plan`
itself remains read-only.

**Older schemas and data preservation.** Ordinary read commands never migrate
or rebuild an existing database, including schema 0 from early `br` and Go
`bd`. `info`, `where`, and configuration inspection read the original database
through their legacy-schema diagnostic readers. Supported issue queries can
read `issues.jsonl` in a private in-memory database instead, with a warning
that database-only records are retained in SQLite and may be absent from that
view. Commands without a safe reader refuse with migration guidance.
Ordinary reads also never import or update sync bookkeeping. When JSONL has
changed, an issue query returns `SYNC_CONFLICT` with explicit
`br sync --import-only` guidance. Use `--allow-stale` or `--no-auto-import` to
inspect the existing database without importing. An old receipt format alone
does not require synchronization for a read, so inspecting an upgraded release
database preserves its guarded undo. Mutating commands retain automatic import
when enabled. Disabling fast-open does not disable read-only protection.
Read-only paths inspect coherent private copies of the database
family, so even opener registration and shared-memory reader marks cannot
change the tracker. This includes `info --json`, routed issue reads, and
discovery from nested directories. Sync status and reconciliation or
source-path migration planning use the same protection without requiring the
flag pair. If a safe snapshot cannot be read, the command refuses instead of
opening the original database for recovery.

The explicit migrator can upgrade the attested schema-4 layout from released
`br 0.1.27`, or reviewed source schemas 13-19, through the migration below.
The migrator witnesses the complete database and retains a recovery bundle
and undo receipt. A version stamp alone does not establish eligibility:
unreviewed core columns, constraints, indexes, or reserved destination tables
stop the command. Unsupported versions, including 0 and 7, remain refused. A
refused migration never falls through to automatic JSONL reconstruction, and
the error preserves its specific refusal reason.
The schema-19 to schema-20 transition described below requires an explicit
`migrate-schema apply` or `heal`. Ordinary writes, including
`sync --import-only`, refuse a database that needs that transition and name
the inspection command; they do not install its missing structures. Generic
`doctor --repair` also refuses a readable schema-19 source before creating a
repair session or reconstructing data from JSONL.

**Current-version maintenance also requires an admitted layout.** A database
must satisfy the complete schema-20 contract, including the gate reporter audit
fields. A current version stamp does not authorize generic table reconstruction. Before ordinary schema maintenance, br checks the declared
columns, constraints, primary and foreign keys, and existing indexes of its
core and workflow tables. Extra authoritative columns, changed constraints,
missing authoritative tables, and unknown index definitions refuse before
schema changes. A missing `issues` table in a database declaring the current
version is not treated as a fresh tracker. Preserve the original family and
resolve the unsupported layout explicitly; JSONL import cannot decide which
database-only fields or history may be discarded.
Admission, permitted DDL and the final runtime-layout check share one write
transaction. The version, pending-merge ownership and layout are checked again
after acquiring that transaction, so an earlier inspection cannot authorize
changes to a different source.

Missing br-owned indexes remain repairable when the table declarations and
every present index have the expected semantics and the missing names are
unoccupied elsewhere in the database. Index restoration keeps the existing
tables and rows in place, including sparse `config`/`metadata` row IDs and
duplicate-key precedence. It does not replay historical value normalization
or retire an operator's index merely because it uses an old br index name.
The derived blocked-cache exception admits only its known three-column
nullable legacy layout or an absent cache; unknown extensions remain refused.
Replacing the legacy cache also refuses foreign keys from other tables that
could lose records when their parent is dropped. Recreating a cache marks its
derived `blocked_cache_state` metadata stale in the same transaction, preserving
the marker rows and their row IDs, including duplicates. Reads then compute
blocking from the authoritative relations without repopulating the cache.
Index-only restoration leaves the marker and other records intact.

Generic `doctor --repair` uses the same layout admission before starting a
repair session. A readable, unsupported current layout returns the structured
`schema_current_layout_unsupported` refusal, including in dry-run mode. The
`--unsafe-auto-fix`, `--only`, `--skip`, and repeated-repair options do not bypass
this boundary. A failed storage open or an empty history snapshot is not proof
that the source contains no database-only state.

For a positively admitted missing-index or derived-cache layout,
`doctor --repair --dry-run` advertises
`doctor.repair_current_schema_maintenance`. Actual repair runs the dedicated
maintenance transaction, rechecks the resulting layout, and finishes with a
fresh diagnostic report. Other findings remain for separate diagnosis; this
invocation performs no JSONL reconstruction or additional fixers.
Its filter ID is `fm-schemas-current-runtime-maintenance`. Excluding this fixer,
failing maintenance, or failing to verify its result stops repair with the
`schema_current_maintenance_required` refusal; these outcomes never authorize
JSONL reconstruction. Catalog-read failures remain distinct
from positive evidence of an unsupported layout and follow the separate
corruption-recovery gates. A positively identified pending sync merge also
refuses generic repair previews; dry run never proposes fixers while that
receipt owns the database.

Fresh initialization and the intentional data reset used by force import are
separate paths. A reset validates the intact runtime layout inside its write
transaction before dropping any data tables. Foreign keys from retained tables
into the reset set refuse instead of cascading changes into retained records.

Inspect the available migration and stale-schema audit with:

```bash
br doctor migrate-schema plan --json       # reviewed lossless migration
br doctor migrate-schema heal --dry-run --json  # inspect explicit heal safety
```

`plan`, `heal --dry-run`, and `undo --dry-run` use verified private snapshots
without creating source lock files or changing the tracker. Plans remain
bound to the original database path and state. Previewing undo still validates
the receipt, backup, and preservation proofs; actual apply or undo repeats its
checks under exclusive write authority.

**v0.7.6 schema-19 to schema-20 upgrade.** A database can declare schema 19 while
still lacking the indexed JSONL receipt table and durable close attribution.
Main introduced those requirements in
[`6b8fd6c9`](https://github.com/Dicklesworthstone/beads_rust/commit/6b8fd6c90d1ac2cc746f2dc07e14aa2a11ae8d03)
(`jsonl_row_receipts`) and
[`dc46e68b`](https://github.com/Dicklesworthstone/beads_rust/commit/dc46e68bf77d0582cb3fcd8f0908319a98a9bc16)
(`close_metadata.closed_by`) without changing `user_version`. The old heal
probe compared only the version, while ordinary readers and migration planning
checked the runtime layout. That produced the read refusal and contradictory
`heal_needed: false` reported in
[#596](https://github.com/Dicklesworthstone/beads_rust/issues/596).

`doctor --json` reports the required migration as `schema.runtime`; `plan` and
`heal --dry-run` inspect the source layout. Fresh plans target the current
schema 21 and report `forecast.gate_reporter_columns_added: true` and
`forecast.comment_revisions_added: true`. The reviewed migration adds nullable
`gate_result_history.assignee_at_report` and `override_reason` (schema 20), the
portable comment revision metadata (schema 21), plus either of the older
runtime additions when still absent. These known
additions do not authorize arbitrary schema repair. Pending merge metadata
refuses the transition, including an empty or malformed receipt. Preserve the
database family and complete or diagnose the pending merge against its
original schema with a compatible binary; deleting its metadata does not
resolve the merge.

Previously installed same-version schema-19 receipts retain their original
`schema19_runtime_upgrade.jsonl_row_receipts_created` and
`closed_by_column_added` meanings for guarded recovery and undo. Fresh plans
use the versioned 19-to-20 migration; historical receipt compatibility does
not admit a schema-19 database to ordinary schema-20 operation.

Apply the plan token using the lifecycle below, or run
`br doctor migrate-schema heal` to plan and apply the same reviewed upgrade.
The migrator constructs and verifies a private candidate before installing it.
Every existing source column, raw value and storage class, row multiplicity,
application/operator table hidden row ID, sequence name/high-water value, and
admitted operator schema must survive. SQLite's sequence catalog's own internal
row IDs are not application identities when each sequence name is unambiguous.
Duplicate `sqlite_sequence` names, including names differing only in ASCII
case, refuse migration before a plan token is issued: their row order can
change future ID allocation, so a rowid-independent preservation proof is
insufficient. Keep the original database and resolve that allocation state
explicitly; the migrator does not discard or merge sequence reservations.
New receipts start empty and newly
added `closed_by`, `assignee_at_report`, and `override_reason` values start
`NULL`; existing receipt rows, known closing actors, and every historical gate
verdict remain exact. Event history, configuration and metadata, workflow and
capacity records, relations, dirty/export bookkeeping, child allocation
reservations and extension-table records remain in active storage. No audit
actor is guessed and no issue is reconstructed from JSONL. JSONL and
configuration files remain untouched.

New plans from schema 19 also include `forecast.schema19_preservation`:

```json
{
  "profile": "schema19-layout-preservation-v3",
  "source_sha256": "<digest of the complete source preservation witness>"
}
```

This versioned proof binds the original records, application/operator row IDs,
sequence reservations and admitted schema into the plan token. SQLite TEXT
uses its exact stored bytes, including invalid UTF-8. Distinct byte payloads
with the same replacement-character display and rowid-only changes that alter
duplicate configuration or metadata precedence invalidate the reviewed plan.
Schema fingerprints also retain identifier quoting: changing an operator
view's `SELECT "missing"` into `SELECT missing` can change a string literal
into a missing-column error and therefore requires a fresh plan.
Apply verifies the proof before building and
installing the candidate; interrupted completion and undo verify it against a
private copy of the retained source family. Earlier installed receipts retain
their original v1/v2 token encodings for guarded recovery and undo, with the
same stricter live schema comparison before restoring any database files.
An earlier uninstalled layout-upgrade plan must be regenerated to obtain the
new source proof.

Fresh migration sets `PRAGMA user_version` to 20. The new gate audit layout
and the earlier `close_metadata` addition are incompatible with v0.7.6.
**An executable-only downgrade is unsafe.** Keep the full recovery bundle. The upgraded binary's
receipt-bound `undo` restores the original database family only while the
applied state is unchanged; it refuses to discard subsequent writes. Undo
restores the actual source layout. If an earlier main build had already added
`closed_by`, that source was already incompatible with v0.7.6; undo does not
turn it into a v0.7.6 database. Use a binary compatible with the restored layout.
Otherwise, restore the complete pre-upgrade database family through a
separately reviewed recovery, accounting for any later work.
Do not test an older executable against the live upgraded database: even a
command that refuses the layout can create or change database sidecars during
startup. Any compatibility probe must use a disposable copy of the complete
family. Return to the older executable only after the guarded restore and
after verifying that it supports the restored source layout.

After a successful upgrade, a fresh plan and heal preview report no work for
the healthy canonical layout. Reusing the completed run's token refuses and
asks for a new plan. If installation was interrupted, applying the same token
uses the existing recovery protocol to identify the live generation, retain
the original family and complete or refuse the run safely.

When recovery restores the exact original family before retrying installation,
it retains any earlier `failed.json` unchanged and records
`preinstall-restored.json`. That terminal receipt binds the commit-ready and
failure receipts to the verified original raw and logical state. It ends the
old installation intent, so its earlier partial-family failure observation
cannot block reads after a successful retry. Missing, inconsistent, or
conflicting completion evidence still refuses; ordinary reads never create
this receipt or finish a recovery.

`heal` attempts the same reviewed migration and refuses if that migration is
unavailable or fails. Its dry run uses the same private database snapshot,
eligibility checks and plan token as `plan`, including actual runtime shape
and integrity. A healthy canonical layout is a no-op, repairable current-schema
integrity diagnostics can require explicit maintenance, and an unknown layout
or unsupported future version is refused. Its supplementary audit identifies
state that JSONL cannot represent: event history, configuration and metadata,
unknown tables or columns, and database-only issues and relations. Even an issue-only source
cannot authorize live reconstruction: the former rebuild-and-replay path
could leave partially restored active state after an interruption. Until a
reviewed migration with a crash-safe installer exists for that source schema,
the original active database stays in place. `--discard-db-only` cannot bypass
this refusal or authorize discarding history or configuration. Keep the
complete database family and use a compatible release to inspect it. A
retained backup is recovery evidence, not permission to remove authoritative
records from active storage. Explicit corruption recovery and migration
recover/undo retain their separate safety checks and backup protocols.

A failed JSONL audit does not make an eligible raw-record migration unavailable:
the dry run reports its planner result and audit error separately. An audit
cannot turn a refused migration into an eligible one.

The explicit receipt-bound lifecycle is available for supported older versions,
including the reviewed schema-19 to schema-20 transition:

```bash
# Read-only inspection. Save and review the complete JSON receipt.
br doctor migrate-schema plan --json > migration-plan.json

# Apply only if the database still matches the exact reviewed plan.
br doctor migrate-schema apply \
  --plan-token "$(jq -r .plan_token migration-plan.json)" \
  --json > migration-applied.json

# Verify that undo is still safe without changing the database.
br doctor migrate-schema undo \
  "$(jq -r .run_id migration-applied.json)" \
  --dry-run --json

# Restore the exact pre-migration SQLite family if necessary.
br doctor migrate-schema undo \
  "$(jq -r .run_id migration-applied.json)" \
  --json
```

`plan` accepts the explicitly reviewed transitions from source schema 4 (the
released `br 0.1.27` layout), 13, 14, 15 (the #388 gate-history schema), 16 (the
#384 capacity-exemptions schema created by the released v0.2.19 binary), 17
(capacity occupancy), 18 (prerequisites), 19 (typed dependency identity), and
20 (gate reporter audit fields) to the current schema 21. The
schema-4 profile appends the
local provenance, agent context, prerequisite, and event attribution columns,
creates the missing empty workflow tables, and refreshes only the derived
issue content hashes. It preserves original issue, relation, event, and
configuration row IDs, duplicate metadata keys, dirty markers, export receipts,
extension tables, and sequence high-water marks. Database-only records remain
active after the upgrade. The plan reports this proof in
`legacy_v4_conversion`; apply and undo verify the complete projected state
before replacing the active database.

The schema-13 hash refresh also preserves every original dirty marker and
export receipt, including timestamps, raw SQL values, orphan records, and row
IDs. It changes only the derived issue hashes after strictly decoding every
input. Its forecast includes
`content_hash_refresh_profile: "v13-preserve-bookkeeping-v1"`; the plan token
binds that record-preserving behavior, and verification checks the exact
destination hashes. Unsupported hash inputs refuse before a migration run or
backup is created. Old, unfinished plans must be regenerated. Receipts for
already installed historical migrations remain available for verified undo.

Each source runs exactly the version-gated step chain it is missing —
content-hash rebuild (13→14), transition-scoped gate history (→15), capacity exemptions (→16), and
capacity occupancy (→17), the prerequisite field (→18), typed dependency
identity (→19), and nullable gate reporter audit evidence (→20).
`gate_reporter_columns_added` reports the last addition; historical assignment
snapshots and override reasons remain unknown. `prerequisites_column_added`
reports the prerequisite field and preserves
existing issue values with an unset prerequisite field. The
`dependency_type_key_added` step widens the dependency key to include its type,
preserving existing rows and row IDs. Its deterministic token binds the absolute database
path, a complete logical row/schema witness, and the exact migration forecast.
The receipt reports every raw SQLite family member, but raw page/WAL/SHM/journal
layout is deliberately not token-bound: process close and checkpoint may
rewrite or retire those files without changing database semantics. `apply`
captures and verifies a fresh byte-exact family backup after logical-token
validation and before migration.

New forecasts also record `application_id`, SQLite's persistent application
identifier. Changing that header value invalidates the plan even when schema
and table rows are unchanged. Apply preserves it, and undo refuses a later
change, including one committed only in WAL. Historical receipts keep their
original token encoding; their retained source family supplies the identifier
for recovery verification. Prepared undo resumes reassemble and verify the
receipt-bound applied family privately before proceeding.

`apply` and non-dry-run `undo` require sole-opener access before observing or
replacing the live generation. They retain the cooperative opener lease,
engine namespace locks and native SQLite locks on both the original and
replacement main files through installation, rollback and durable receipt
publication. An open native SQLite transaction therefore refuses the operation
with `SYNC_CONFLICT`; close other `br` and SQLite connections, then retry. If
that transaction commits newer work, generate a fresh plan; undo refuses to
discard it. Hard-linked main files are refused because replacing one pathname
cannot upgrade every alias safely. Inspection uses verified private copies
while replacement locks are held. `plan` and dry-run `undo` remain observational
and do not acquire these replacement locks.

An interrupted apply or undo can leave the main file readable before its
matching sidecars have reached their final locations. Ordinary database
commands therefore inspect the retained migration receipts before opening,
repairing, importing into, or initializing that database. An unfinished or
unverifiable transition refuses with its recovery directory and, when the
receipt chain is valid, the exact `apply --plan-token` or `undo` command to
resume. `plan` and `heal --dry-run` use the same check; they cannot declare an
intermediate family healthy. Plain `doctor` reports
`db.schema_migration_pending` and skips database engine probes. Explicit
apply/undo recovery remains available, as do `info` and explicit JSONL-only
reads for diagnosis. During an unfinished transition, `info` reports paths and
engine details but omits database-derived issue counts, configuration, schema,
and projections. Its optional `database_inspection_error` explains the refusal.
`config list` and `config get` refuse to present merged configuration until the
transition finishes, including when invoked with `--no-db`, because these
commands normally include the database configuration layer. `config path` and
`config schema` remain available.

Once an undo has begun, `apply` refuses to start another migration until that
run's explicit `undo` completes. Restoring the original main file alone does
not finish undo: its retained sidecars and completion receipt must agree too.
After verified completion, a fresh upgrade is allowed as usual.

Completed runs and failures that attest exact restoration of the original
family permit subsequent ordinary work. Startup checks receipts without
rehashing archived database payloads. Private read snapshots verify an
unchanged receipt generation before returning, without creating lock files in
the original directory. This protection depends on retaining the recovery
receipts with the tracker; native SQLite clients and older `br` binaries do not
consult them.

On Linux and macOS, `apply` and non-dry-run `undo` first test the filesystem's
exchange-rename behavior using temporary locked files beside the database.
Some shared mounts report a successful exchange while replacing one file
instead of swapping both. Such a mount is refused before migration or recovery
can replace the live database; the diagnostic retains the probe directory.
Use the native macOS binary or a native Linux volume for those migrations.
The installation's database-identity witnesses remain mandatory after this
preflight. `plan` and dry-run `undo` do not create probe files.

The version stamp alone does not establish eligibility. Planning also checks
the core table declarations and complete definitions of present core indexes.
Historical layouts with extra columns, incompatible keys or constraints, or operator indexes on core tables
are refused before a token is issued. Schema 19 can represent parallel typed
edges, but this does not admit arbitrary historical table layouts. Migration
will not silently choose one edge. Keep
the source database and resolve the named table before planning again. Known
index definitions can be recreated during maintenance; operator tables outside
the core schema remain preserved by the existing migration and undo workflow.
The released dependency accelerators `idx_dependencies_depends_on_type_issue`
and `idx_dependencies_issue_type` are recognized during the schema-19 key
upgrade only with their exact original column order, non-unique keys,
ascending BINARY comparisons, and absence of a partial predicate. A changed
definition under either name still refuses migration. Retiring these derived
indexes does not exempt any source table, record, or sequence reservation from
the complete preservation checks.
An operator foreign key referencing the old dependency pair key is refused:
it needs a typed relationship definition before that key can be widened.

One additional legacy schema-15 layout has a separately checked conversion.
Its forecast includes `legacy_v15_conversion`, identifying the profile,
projected table witnesses, and seven redundant legacy indexes to retire. This
layout already has a typed dependency key; conversion preserves its raw types,
timestamps, creators, metadata, thread IDs, and row IDs, including archived
cycles. Comments and events keep their IDs, and their new sequence counters
start at the existing maximum (or zero for empty tables). Existing sequence
reservations for other tables are preserved.

Admission requires the exact reviewed legacy declarations and index
definitions. The removed `dirty_issues.content_hash` column must contain only
NULLs; `last_child` must represent every existing direct child, and the legacy
`next_child_number` cannot reserve a later allocation. Values that would change
storage class during copying or dependency type spelling during JSONL
interchange refuse before approval. This includes mixed-case custom names and
case-distinct keys that would collapse on reimport. Incoming foreign keys to
rebuilt tables, persistent triggers, and unexplained extensions refuse before a
token is issued. Operator tables retain their data and schema witness; changes to their
constraints or hidden row IDs invalidate the plan or undo. Candidate
verification must match every projected table before installation. The exact
undo backup covers the database and its WAL, SHM, and rollback journal;
namespace admission sidecars are coordination state outside that byte-copy
receipt.

`apply` re-plans under database-family write authority and rejects stale tokens
before allocating a run. It writes a verified, private recovery bundle and a
prepared receipt before running the reviewed steps in one `BEGIN IMMEDIATE`
transaction. The applied receipt records the complete before/after witnesses,
actual effects, post-commit attestation, and an undo command. A committed
migration that fails post-commit attestation still receives an undo-capable
receipt and is reported as an error.

`undo` hash-validates the prepared/applied receipt chain and recovery bundle,
then refuses if the complete post-migration logical state changed. Raw-family
equality is the fail-closed fallback only when post-commit logical attestation
could not be captured; ordinary SQLite checkpoint churn is not mistaken for
user data. Undo moves the applied SQLite family into a retained quarantine
before restoring the byte-exact pre-state; it never deletes the displaced
state. An interrupted undo resumes component by component, and a completed
undo is idempotent. Recovery directories are mode `0700` and receipt/backup
files are mode `0600` on Unix. Runs are retained under
`.beads/.br_recovery/schema-migrations/`.

---

### info

Show workspace diagnostics and metadata.

```bash
br info [--schema] [--whats-new] [--thanks]
```

---

### where

Show the active `.beads` directory (after redirects, if any).

```bash
br where
```

---

### schema

Emit JSON Schemas for agent/tooling integrations.

```bash
br schema [TARGET] [OPTIONS]
```

**Targets:** `all`, `issue`, `issue-with-counts`, `issue-details`,
`ready-issue`, `stale-issue`, `blocked-issue`, `tree-node`, `statistics`,
`coordination-status`, `additive-reconciliation`, `vcs-status`, `error`, and
`commands`.

**Options:**
| Option | Description |
|--------|-------------|
| `--format <FMT>` | Output format: text, json, toon |
| `--stats` | Show token savings stats when using TOON output |

---

### version

Show version information.

```bash
br version
```

---

### audit

Record and label agent interactions.

```bash
br audit [OPTIONS]
```

Appends to `.beads/interactions.jsonl`.

**Subcommands:**
| Command | Description |
|---------|-------------|
| `record` | Append one interaction entry |
| `coordination` | Record coordination status rows as audit interactions |
| `label` | Label a prior interaction entry |
| `log` | View audit entries for an issue, or for every issue since a time |
| `summary` | Summarize interaction counts |

#### audit log

`audit log <ID>` lists one issue's events (the append-only `events` table),
newest first. `--since <TIME>` keeps only events at or after that time
(RFC 3339, `YYYY-MM-DD`, or relative such as `-1h` or `-7d`). Without an issue
ID, `--since` is required and the log covers every issue in the workspace in
one read, so a supervisor can ask what moved since its last look and who moved
it:

```bash
br audit log --since 2026-10-23T09:00:00Z --json
```

The single-issue JSON is `{"issue_id": ..., "events": [...]}`. The cross-issue
JSON is `{"since": ..., "events": [...]}`, where each event also carries its
`issue_id`. Events keep the same fields in both: `id`, `event_type`, `actor`,
`timestamp`, and `old_value`/`new_value`/`comment` when present.

#### audit coordination

`audit coordination` turns a `br coordination status` snapshot into durable
`coordination_incident` rows in the existing `.beads/interactions.jsonl` audit
log. It does not create a second coordination datastore.

```bash
br coordination status --json \
  | br audit coordination --stdin --command "br coordination status --json" --json
```

Input may be a `br.coordination.v1` status object with `claims`, a JSON array,
or JSONL rows where each row is either a claim or a wrapper with `claims`.
Each recorded row stores bounded normalized fields in `extra`: `command`,
`issue_id`, `classification`, `evidence_summary`, `snapshot_hash`, and
`suggested_action`. The snapshot hash is computed from stable JSON with object
keys normalized, so equivalent key order produces the same hash.

The text output prints one interaction id per recorded claim. JSON and TOON
output return:

```json
{
  "recorded": 1,
  "snapshot_hash": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
  "ids": ["int-..."]
}
```

---

### history

Manage local history backups.

```bash
br history <COMMAND>
```

**Subcommands:**
| Command | Description |
|---------|-------------|
| `list` | List backups |
| `diff <BACKUP>` | Compare a backup with its target JSONL |
| `restore <BACKUP>` | Restore from backup |
| `prune [--keep N] [--older-than DAYS] [--max-bytes BYTES]` | Remove oldest complete backup+metadata pairs by per-target count/age and an optional global logical-byte budget |

**Notes:**
- Backups are created during `br sync --flush-only` when overwriting a JSONL file inside `.beads/`, including custom `BEADS_JSONL` paths that still target `.beads/`.
- Ordinary automatic rotation applies a 1 GiB global logical-byte budget across
  all target stems after the per-target count/age limits. Set
  `BR_HISTORY_MAX_BYTES` to an integer byte count to override it. Protected
  pre-salvage evidence is excluded from automatic rotation.
- Byte-budget pruning removes the oldest complete snapshot+metadata pairs
  deterministically. The globally newest pair is retained even when that one
  snapshot alone exceeds the budget; every older eligible pair is removed.

---

### changelog

Generate changelog from closed issues.

```bash
br changelog [OPTIONS]
```

**Options:**
| Option | Description |
|--------|-------------|
| `--since <DATE>` | Include issues closed since date |
| `--format <FMT>` | Output format: markdown, json |

---

### lint

Check issues for missing template sections.

```bash
br lint [OPTIONS] [IDS...]
```

With `IDS`, exactly those issues are linted, whatever their type and status;
`--type` and `--status` apply only when no IDs are given.

**Options:**
| Option | Description |
|--------|-------------|
| `-t, --type <TYPE>` | Only lint this built-in issue type (bug, task, feature, epic, chore, docs, question) |
| `-s, --status <STATUS>` | Filter by status (default: open; `all` for every status) |

**Required sections (built in, per issue type):**
| Type | Sections |
|------|----------|
| bug | Steps to Reproduce, Acceptance Criteria |
| task, feature | Acceptance Criteria |
| epic | Success Criteria |
| other types | none |

A section counts as present when the description has a `#`-style heading with
that name (any level, case-insensitive, optional trailing colon) followed by at
least one non-blank line before the next heading of the same or a higher level.
Deeper headings and the fence lines of an empty code block are not content.
Underlined (setext) headings, and headings inside code blocks or block quotes,
don't count. Acceptance Criteria is also
satisfied by a non-empty `acceptance_criteria` field (`br create
--acceptance-criteria`). The lists are fixed; they are not configurable.

---

## Utilities

### upgrade

Upgrade br to the latest version.

```bash
br upgrade [OPTIONS]
```

**Options:**
| Option | Description |
|--------|-------------|
| `--check` | Check for updates without installing |
| `--force` | Force reinstall current version |

---

### completions

Generate shell completions.

```bash
br completions <SHELL>
```

**Shells:** bash, zsh, fish, powershell

**Example:**
```bash
# Add to ~/.bashrc
br completions bash >> ~/.bashrc
source ~/.bashrc
```

---

## Exit Codes

| Code | Category | Description |
|------|----------|-------------|
| 0 | Success | Command completed successfully |
| 1 | Internal | Internal error |
| 2 | Database | Database error (not initialized, schema mismatch) |
| 3 | Issue | Issue error (not found, ambiguous ID) |
| 4 | Validation | Validation error (invalid input) |
| 5 | Dependency | Dependency error (cycle detected, self-dependency) |
| 6 | Sync/JSONL | Sync error (parse error, conflict markers), or an `--if-unchanged` precondition that no longer holds |
| 7 | Config | Configuration error |
| 8 | I/O | I/O error (file not found, permission denied) |

---

## Environment Variables

| Variable | Description |
|----------|-------------|
| `BEADS_DIR` | Override `.beads` directory location |
| `BEADS_JSONL` | Override JSONL file path (requires `--allow-external-jsonl`) |
| `BD_ACTOR` | Default actor name for audit trail |
| `EDITOR` | Editor for `br config edit` |
| `NO_COLOR` | Disable ANSI color in text output and diagnostics when nonempty, including when `display.color=true`; an empty value leaves color selection unchanged |
| `TERM=dumb` | Disable ANSI color in text output and diagnostics, including when `display.color=true` |
| `RUST_LOG` | Logging level (debug, info, warn, error) |

Recommended routine default:

```bash
export RUST_LOG=error
```

This keeps successful commands readable by suppressing low-level dependency logs. Override it with `debug`/`trace` when troubleshooting.

---

## JSON Output Schemas

### Issue Object (list, show, ready)

```json
{
  "id": "bd-abc123",
  "title": "Issue title",
  "description": "Full description text",
  "design": "",
  "acceptance_criteria": "",
  "notes": "",
  "status": "open",
  "priority": 2,
  "issue_type": "task",
  "assignee": "alice",
  "owner": "owner@example.com",
  "created_at": "2025-01-15T10:30:00Z",
  "created_by": "bob",
  "updated_at": "2025-01-16T14:20:00Z",
  "close_reason": "",
  "closed_by_session": "",
  "source_system": "",
  "deleted_by": "",
  "delete_reason": "",
  "sender": "",
  "dependency_count": 0,
  "dependent_count": 3
}
```

### Dependency Object

```json
{
  "issue_id": "bd-abc123",
  "depends_on_id": "bd-def456",
  "dep_type": "blocks",
  "created_at": "2025-01-15T10:30:00Z",
  "created_by": "alice"
}
```

### Sync Status Object

```json
{
  "db_path": ".beads/beads.db",
  "jsonl_path": ".beads/issues.jsonl",
  "db_modified": "2025-01-16T14:20:00Z",
  "jsonl_modified": "2025-01-16T14:15:00Z",
  "db_issue_count": 150,
  "jsonl_issue_count": 148,
  "dirty_count": 2,
  "status": "db_newer"
}
```

### Error Object

```json
{
  "error_code": 3,
  "message": "Issue not found: bd-xyz999",
  "kind": "not_found",
  "recovery_hints": ["Check the issue ID", "Use 'br list' to find issues"]
}
```

---

## See Also

- [README.md](../README.md) - Project overview
- [AGENTS.md](../AGENTS.md) - Agent integration guide
- [SYNC_SAFETY.md](SYNC_SAFETY.md) - Sync safety model
