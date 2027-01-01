# br sync Safety Model

> How `br sync` keeps your repository safe.

---

## Overview

`br` (beads_rust) is a local-first issue tracker. This document covers the
safety model for the `br sync` command, which synchronizes your SQLite database
with a JSONL file for git-based collaboration.

With the default `.beads/` paths, database/JSONL synchronization operates
inside the workspace metadata directory without executing Git. External JSONL paths require
explicit opt-in and remain subject to extension, symlink, traversal, and `.git/`
guards.

---

## What br sync Does

| Operation | Description |
|-----------|-------------|
| **Export** (`--flush-only`) | Writes issues from SQLite to `.beads/issues.jsonl` |
| **Import** (`--import-only`) | Reads issues from JSONL into SQLite |
| **Salvage import** (`--import-only --skip-invalid-records`) | Explicit additive recovery: removes invalid records after preserving an exact protected source backup, then imports the validated survivor generation |
| **Merge** (`--merge`) | Three-way merge of base snapshot, SQLite, and JSONL |
| **Additive reconciliation** (`--reconcile-additive`) | Plans exact-ID recovery of JSONL-only rows while preserving SQLite-only rows and events |
| **Additive apply** (`--reconcile-additive --apply`) | Applies a conflict-free, hash-bound additive plan transactionally |
| **Source-path migration** (`--migrate-source-repo-path`) | Reconciles DB/JSONL rows and plans normalization of every `source_repo_path` to the canonical current workspace while preserving portable `source_repo` names |
| **Rebuild** (`--import-only --rebuild`) | Treats JSONL as authoritative and rebuilds SQLite from it |
| **Status** (`--status`) | Shows database/JSONL sync state without probing VCS |
| **Stage** (`--stage <ID>...`) | Publishes selected issues and their portable history to the Git index in one update |
| **Check** (`--check [REV]`) | Verifies issue ordering, unique IDs, history checksums and anchors for a staged or committed pair |

Ordinary sync modes default to files in `.beads/`. The two Git modes above
require an explicit request. Staging writes the new blobs and the index.

---

## What br sync Will NEVER Do

These are explicit design non-goals for the sync command. `br sync` will never:

1. **Stage changes automatically** - Index publication requires `--stage` and exact issue IDs
2. **Modify arbitrary worktree paths** - DB/JSONL writes default to `.beads/`; external JSONL paths require explicit opt-in
3. **Install or invoke git hooks** - Fully manual hook setup if desired
4. **Run as a daemon** - Simple CLI only, no background processes
5. **Auto-commit changes** - Every git operation requires explicit user action
6. **Connect to external services** - Offline-first, no network calls

### Writing your own pre-commit hook

A hook that runs `git add .beads/` or stages the full working exports will
override selective staging. When using `br sync --stage`, a validation-only
hook can run `br sync --check` on the staged pair.

If you add a hook that flushes and stages `.beads/issues.jsonl`, make it
respect path-limited commits. `git commit --only <path>` and
`git commit <path>` build the commit from a temporary index
(`$GIT_INDEX_FILE` is `.git/next-index-<pid>.lock`), and a `git add` inside
the hook widens that commit beyond the paths the caller named. Skip the
staging step in that mode; the flush itself is still safe:

```sh
#!/bin/sh
br sync --flush-only --quiet || exit 1
case "$(basename "${GIT_INDEX_FILE:-index}")" in
  next-index-*) exit 0 ;;   # path-limited commit: do not widen it
esac
git add .beads/issues.jsonl
```

Other explicitly requested br commands have their own scope: for example,
`br changelog`, `br orphans`, and commit-activity `br stats` inspect git
history, while `br agents`, `br doctor --repair`, `br config`, and `br
completions -o` can write the user-requested files they manage. Those commands
do not weaken the `br sync` invariants described here.

### Explicit VCS diagnostics are separate

`br sync --status --json` retains a compatibility `git_export` object, but it
always reports:

```json
{
  "available": false,
  "reason": "not_probed",
  "diagnostic_command": "br vcs-status --json"
}
```

Run `br vcs-status` only when you explicitly want Git visibility for the JSONL
export. That command is isolated outside both sync source boundaries. Its probe
budget starts before secure source capture; capture, every Git subprocess, and
each in-process blob-hash chunk check the shared deadline between bounded
operations. An individual filesystem read cannot itself be preempted. Subprocess output goes
to anonymous temporary files with hard retained-output caps. On timeout or a
runner failure, br terminates and reaps the direct child before returning;
cleanup can extend past the probe budget. The v2 result compares exact
HEAD/index identities and computes raw Git/SHA-256 hashes in-process from one
immutable no-follow JSONL snapshot. Effective system/global/common/worktree
configuration and repository-local attributes are inspected before any
worktree comparison; configured filters or text conversions make that
comparison explicitly unavailable rather than being executed. The observations
are sequential, not a transactional Git snapshot.

The selected Git executable remains part of the trust boundary. Search and
attribute probes neutralize hooks, filters, prompts, paging, lazy object
fetches, fsmonitor, untracked-cache writes, and inherited Git redirections.
Fixed-key effective-config probes intentionally observe Git's normal
system/global/common/worktree precedence without printing configured paths.
The command is not a process sandbox and does not claim to terminate
arbitrary daemonized descendants. No sync mode calls or delegates to it.

For the distinct risk of database or recovery files already tracked by Git,
run `br vcs-status --runtime-files --json`. This explicit mode inventories the
index under the selected metadata directory without opening database or JSONL
contents. It reports unique paths and their runtime/evidence families,
including tracked files whose working-tree copy is absent. The same bounded
Git runner applies. Indexed ancestor entries that hide the selected directory
or configured database make the inventory unavailable. Timeout, output-limit,
malformed-output, and unsupported encoding failures also produce
`available: false` with no count or file list; callers must not interpret them
as an empty inventory.

The result is informational and limited to the current index. Existing ignore
rules do not untrack committed files, and a zero result does not establish
cross-clone checkout safety. There is no automatic untracking or restoration:
before publishing removals from Git tracking, every affected clone needs its
own complete database and recovery evidence preserved. Otherwise the next
pull can remove a clean clone's live sidecars. Ordinary doctor and sync do not
invoke this audit or turn its findings into a new health-check failure.
The separate [tracked-runtime auditor](reliability/TRACKED_RUNTIME_AUDIT.md)
additionally inspects HEAD and optional incoming commits across one or more
worktrees; it has its own operator-facing result and exit-code contract.

---

## Safety Guards

### Existing database preservation

Automatic recovery does not replace an existing SQLite database with JSONL
after an open, probe, or mutation failure. JSONL cannot establish preservation
of event history, configuration, metadata, allocation reservations, or
operator-owned tables. Refusal retains the original database family and directs
the operator to `br doctor --json` for inspection. An ordinary import also
refuses implicit reconstruction when its integrity check reports damage.

Duplicate configuration and metadata keys remain visible in doctor diagnostics
without triggering reconstruction. Reads use the highest row ID for each key;
reading a duplicate never removes the other records. Deliberately requested
`sync --import-only --rebuild` remains a separate, best-effort operation. It
retains the original family for rollback, but JSONL alone cannot restore every
database-only record. A missing database can still be initialized from JSONL
when no retained WAL or journal data makes that unsafe: `br sync --import-only`
or the first mutation does it, as in a fresh clone. A read refuses instead of
creating the database, and `br --no-db <command>` reads the JSONL without
creating one.

### Export Guards

| Guard | What it prevents | Override |
|-------|-----------------|----------|
| **Empty DB guard** | Exporting 0 issues over a JSONL with N issues | `--force` |
| **Stale DB guard** | Exporting when DB is missing issues from JSONL | `--force` |
| **Unimported content guard** | Replacing unread JSONL payloads, including edits and comments on existing issue IDs, or treating preserved peer changes as imported | Explicit `sync --flush-only --force` |
| **Imported omission guard** | A full export republishing clean local issues omitted by an accepted import | Explicit reconciliation with `sync --merge`, or deliberate `sync --flush-only --force` |
| **Comment revision guard** | Replacing a known comment revision with stale content, or omitting an issue carrying a removal marker | **None**; first reconcile comment revisions. Explicit whole-issue hard purge retains its intentional-omission semantics |

### Branch changes and pending local work

An ordinary import preserves issues that exist only in the local database.
An omission can come from a different branch or a peer purge; it is not enough
evidence to delete the local issue or to publish it again. Already-flushed,
omitted issues therefore stay clean and do not set `needs_flush`. Existing
dirty markers remain intact, and a later explicit edit to an omitted issue
publishes that issue and its relations normally.

Automatic import refuses when it would keep a local version whose synchronized
payload differs from the incoming row, apart from compatible comment revision joins. This
includes older or equal-timestamp external edits and attempts to restore a live
row over a local tombstone. A restored file may represent an intentional Git
revert or an older branch; timestamps and a clean database cannot distinguish
those intentions. The refusal occurs before the requested command and rolls
back the whole import, including earlier rows and synchronization receipts.
JSONL and the merge anchor remain intact for explicit reconciliation.

Automatic import also refuses when JSONL assigns a different issue to an ID
that already exists locally, even if the original issue appears under a new
ID in that file. Matching issue content cannot establish that its database-only
events, gate approvals, capacity evidence, allocation reservations, local paths,
or operator-owned records moved with it. The refusal happens before any import
rows or receipts change and leaves the original identities and evidence intact.
Preserve the database and reconcile issue identities together with their owned
records before importing. Explicit import retains its existing behavior and can
attach local evidence to the wrong issue; choosing it does not prove a lossless
identity transfer.

Automatic import also refuses if existing database records reference missing
issues and import would discard them through relation replacement or orphan
cleanup. The refusal names the affected tables, columns, and row counts before
any import rows or receipts are changed. This includes database-only event
history retained by a lossless schema migration. Preserve the database and
inspect it with `br doctor --json` before deciding how to reconcile the missing
issues. Explicit import and cleanup retain their existing behavior and can
permanently delete orphaned records; `issues.jsonl` cannot restore event history.

Child-number counters are durable allocation reservations, including numbers
whose former child issues no longer exist. Automatic import retains those
reservations and their row identities, advances a counter in place only when
an imported child has a higher number, and creates counters for newly observed
parents. It refuses malformed counters transactionally rather than resetting
them and allowing old child IDs to be reused. Explicit import keeps its
deliberate counter-rebuild behavior.

A newer row is held to the project workflow policy when `.beads/policy.yaml`
enforces `workflow.transitions` (GitHub #540). Import sees only the status
another clone ended at, so it asks whether any sequence of permitted moves
leads from the local status to the incoming one. With `open: [in_progress]`
and `in_progress: [closed]`, an `open` issue may arrive `closed`; with
`closed: []`, nothing may follow `closed`. A row that fails this check is not
applied. Automatic import refuses, as above, naming the issue and both
statuses. Explicit `sync --import-only` and `sync --reconcile` keep the local
row, apply every other row, list the kept rows (`workflow_refused` in import
JSON, `skipped_workflow` and `workflow_kept_ids` in the reconcile receipt),
and leave the local row for the next flush to republish. Deletions are not
refused. A close is not refused when its row carries the audit that
`br close --bypass-policy` records (`bypassed_policy` with a non-empty
`bypass_reason`) and its `closed_at` is later than the local row's last
change. `br close --bypass-policy` writes that audit whenever it overrides a
close gate or `workflow.transitions`; a transition it overrode is listed as
`workflow.transitions` in `policy_gates_fired`. The audit stays on a closed
row through later edits, so a close older than the local revision (a peer
that kept editing an old bypassed close while this clone reopened the issue)
is refused like any other unreachable status. The audit is shared repository
data and is taken as recorded: the importing clone's `allow_bypass: false`
does not reject it. `sync --import-only --force` rebuilds the database from
JSONL when the JSONL should win instead.

An explicit import still uses the normal local-winner and tombstone rules. When
an imported row differs from a preserved local version, `needs_flush` records
the outstanding reconciliation. That flag does not authorize a full export to
overwrite unread peer changes or restore unrelated clean omissions. If a full
automatic export would do either, it refuses while keeping the local changes
pending.

Incremental automatic export checks complete row receipts before replacing or
removing a source row. These receipts include comments, relations, timestamps,
and other fields excluded by the issue content hash. It can publish unrelated
local changes while preserving unread peer rows byte-for-byte. Those peer rows
remain pending for explicit import or a mutating command's next auto-import,
even after the exporter records the
new file's hash. A later edit to the same issue still requires reconciliation;
an unrelated publication cannot certify the peer's unread version.

Ordinary CLI reads only inspect freshness. Changed JSONL content produces
`SYNC_CONFLICT` with explicit synchronization guidance; `--allow-stale` or
`--no-auto-import` selects the existing database view. A read never backfills
receipt tables, refreshes stored file witnesses, or promotes itself to writer
authority. An older receipt version with unchanged JSONL is still readable.

During an authorized automatic import, a legacy row may omit attribution that
the database already records for the same closure. Missing attribution can be
retained only when issue identity, creation time, and the nonempty closure time
agree, supplied attribution does not conflict, and every other synced field and
relationship matches. The original source remains uncertified and `needs_flush`
stays set until a later publication includes the retained evidence. This does
not authorize overwriting known attribution or accepting a different closure.

Row receipt version 2 also protects upgrades from older binaries that could
acknowledge a conflicting source without resolving it. Legacy receipts do not
authorize row replacements or a full automatic export. A safe incremental
publication may add a new issue while keeping untouched legacy rows pending
import; publishing that issue does not promote the older receipts. A current
import or explicit reconciliation establishes the authority needed for later
publication. Even an exact row retry cannot prove that omitted database issues
were reconciled. The unread-source flag therefore stays set across incremental
publications until import or a verified full publication resolves it.

Version 3 keeps the same complete-row checks in an indexed receipt table.
When the captured source digest matches the verified publication witness and
no source changes remain unimported, an incremental flush hashes and updates
only its replacement rows and removes only the corresponding deleted receipts.
A changed source still receives the complete comparison; a matching file hash
alone never clears the unread-source flag. Receipt updates, dirty-marker
cleanup, and publication bookkeeping commit in one database transaction.
Version 2 receipts migrate on successful import or publication. An unfinished
merge from an older binary completes with its original schema and receipt
format before the new table is installed, preserving its exact recovery witnesses.

Full automatic export and non-forced explicit export also verify the complete
source generation. Publication remains bound to the captured file and database
authority. A retry after publication but before bookkeeping or merge-anchor
finalization can be certified only when the complete intended export matches
the source payload. Narrow issue hashes cannot establish that equality.
A CLI mutation that has already succeeded keeps its successful exit status
when automatic export fails. Without `--quiet`, stderr reports a warning;
JSON and TOON modes include the structured `AUTO_FLUSH_FAILED` warning code.
The local change stays committed, with JSONL export still pending.

Run `br sync --merge` to reconcile both sides. `br sync --import-only` reads the
current JSONL under the normal rules for local winners and comment revisions;
clean imported omissions can still prevent a later full flush. Use
`br sync --flush-only --force` only when deliberately choosing the database's
full contents over the external file. An empty JSONL before the workspace's
first synchronization is safe to initialize without a prior source receipt.

### Tombstone retention

The workspace's `metadata.json` can set `deletions_retention_days` to a positive
number of days. Export omits a tombstone only after that interval has elapsed
since its known deletion time. An absent or zero setting keeps tombstones
indefinitely; an unknown deletion time never authorizes omission. Retention
changes the JSONL population without deleting the database record or its history.

An issue carrying a redacted or deleted comment is exempt from automatic
tombstone expiration. Its text-free comment markers must remain available to
suppress stale copies on other machines. Explicit whole-issue hard purge can
remove those markers; it also removes this protection for future imports of
older copies.

`br sync --flush-only` applies the current policy even when every database row
is clean. Shortening retention can remove expired tombstones from JSONL;
lengthening or disabling it can restore clean tombstones previously omitted.
Automatic export applies those same population changes when local work is
pending against the same synchronized source generation. With no pending work,
automatic export remains a no-op; use the explicit flush command to apply a
policy change immediately.

Restoring a clean retained tombstone that is absent from JSONL requires current
receipts with no unread source pending. If that population has not been
reconciled, automatic export refuses and keeps the local mutation pending.
This prevents an upgrade or repeated import-skipping commands from restoring a
peer purge before import has recorded the omission.

Incremental export preserves untouched source rows while restoring eligible
tombstones omitted by the local retention policy. A successful import remembers
clean retained tombstones absent from the incoming source, so an unrelated
mutation cannot undo a peer purge by restoring them. That omission remains
remembered even if the tombstone later ages past retention. A later local edit
or deletion of a preserved live issue updates that evidence. Receiving an issue
again in JSONL or performing a deliberate full export also updates it.
Tombstones already expired under the import
policy remain eligible for a later intentional retention expansion. If the
policy was expanded before importing a different generation, an absent retained
tombstone cannot be distinguished from a peer purge; automatic export preserves
that accepted omission. Reconcile explicitly with `br sync --merge`, or use
`br sync --flush-only --force` to deliberately publish the database's retained
history.

Automatic database recovery carries accepted clean omissions with the restored
tombstone history. It keeps genuine unflushed local deletions dirty, and refuses
replacement if the omission evidence or preserved relations cannot be read
completely.

Before removing a clean expired database tombstone, incremental export also checks
that the captured JSONL row is an expired tombstone under the same policy.
A newer live row, recent deletion, unknown deletion time, or unreadable payload
causes refusal and requires reconciliation with `br sync --merge`.

A clean explicit flush that needs to change retention compares the captured
source payloads with the database before allowing a full export. Matching file
or issue hashes alone do not authorize overwriting source content: a previous
incremental export may have preserved external changes while updating the file
witness. A mismatch leaves JSONL and the merge anchor untouched and requests
reconciliation. Existing explicit `--force` behavior is unchanged.

### Import Guards

| Guard | What it prevents | Override |
|-------|-----------------|----------|
| **Conflict marker scan** | Importing unresolved merge conflicts | **None** - must resolve conflicts |
| **Schema validation** | Importing malformed JSON | **None** - must fix JSONL |
| **Ambiguous automatic import** | A skipped conflicting row being acknowledged and later silently overwritten, including older or equal-timestamp external edits | Explicit reconciliation with `sync --merge`; review `--force-db` or `--force-jsonl` when a winner is required |
| **Portable comment identity** | Treating a database-local rowid as global identity, or treating an edited body as a new comment. Legacy identities are derived from the original payload and duplicate occurrence; versioned comments retain that identity across changes | Rowid collisions are reallocated. Malformed revisions and ambiguous mixtures of legacy and versioned identities must be reconciled |
| **Comment privacy** | Restoring text removed by a redaction or deletion, or silently choosing one of two divergent active edits | **None**; terminal states dominate active text, and active conflicts require explicit reconciliation |
| **Tombstone protection** | Resurrecting deleted issues | **None** - by design |
| **Tombstone history preservation** | Dropping known closure, deletion, attribution, or relationship evidence while keeping a deleted record | **None** - conflicting historical facts require reconciliation |

Tombstone protection preserves the deleted state without freezing its history.
Ordinary import fills missing closure and deletion timestamps, reasons, actor
and session attribution, original type, and close-policy bypass evidence from
the same issue on a peer. Older and equal-timestamp records can supply missing
facts too; a newer sparse record cannot erase them. Labels, relationships, and
comments are joined by their revision identities. Import reports changed protected records as
`tombstone_enriched` (also included in `updated`), separately from unchanged
`tombstone_skipped` records. A tombstone deleted while open keeps an unknown
`closed_at`; neither deletion nor import fabricates a close timestamp.

Different nonempty closure or deletion timestamps, reasons, actors, or other
single-valued historical facts cannot all fit in one issue row. Import refuses
the entire transaction on such contradictions, and three-way merge reports a
`tombstone_history` conflict even with a force policy. Keep both source copies
and reconcile the historical facts explicitly; choosing a whole-row winner is
not evidence that the discarded history was false. Bypass reasons or fired
gates with an unknown bypass disposition are also refused when the existing
storage projection cannot represent them, rather than inventing a bypass.

The same join protects tombstones retained during database rebuild and recovery.
Contradictions are checked against the captured source before replacing the
database. Full and incremental exports refuse to replace a tombstone
with a row lacking facts already present in the matching JSONL record, including
under `--force`. Retention can omit an expired tombstone from JSONL after the
database preserves that source's historical evidence; explicit purge retains
its existing intentional-omission semantics. These guards preserve evidence
still available in a database or source file; they cannot reconstruct fields that older versions already
removed from every copy.

### Comment revisions and privacy

Each comment carries a portable identity, a current revision head, content-free
ancestor digests, a generation, a state, and the modifying actor and time. The
original author and creation time stay immutable. Database-local numeric IDs may
be remapped on import; they are not cross-machine identities. Old JSONL without
revision metadata is still accepted. Its identity is derived deterministically
from the original issue ID, author, timestamp, body, and duplicate occurrence.
The first mutation enrolls every sibling comment atomically so identical legacy
comments keep their distinct identities after one is edited.

An older importer may have changed an issue ID before portable comment identities
existed. A later alias file can then lack enough provenance to match its comment
to a known removal marker. Import and collision merging refuse an unmatched
active legacy or generation-zero comment when it is being rekeyed and shares
the original author and creation time of a target redaction or deletion. A
matching portable identity or an already established destination sibling identity
still reconciles normally. Preserve both snapshots for reviewed identity
reconciliation; force flags cannot recover missing provenance. Repeating a stale
alias in the merge base does not establish a distinct comment identity.

| Competing records for one identity | Result |
|------------------------------------|--------|
| Same revision, same contents | No-op, including repeated imports |
| Active ancestor and its descendant | Descendant; clocks and parent issue timestamps do not choose the comment |
| Divergent active edits | Content-free conflict; no implicit last-writer winner |
| Active text and redaction | Redaction with empty text |
| Active text or redaction and deletion | Deletion with empty text |
| Same terminal state on both sides | Deterministic metadata selection; text stays empty |
| Inconsistent attribution, malformed ancestry, or ambiguous mixed enrollment | Refusal before mutation |

These rules apply to ordinary imports, three-way merges, same-count relation
updates, and protected issue tombstones. Whole-issue winner flags cannot override
them. A terminal marker in the supplied merge base remains evidence even when
both descendants omitted it. Full and incremental exports refuse to discard
known revisions from the source; clean rebuild and recovery refuse a source
that cannot preserve a known local edit or removal. Automatic tombstone TTL
does not expire issues carrying comment privacy markers. Additive reconciliation
retains its stricter relation-immutability rule and refuses changes to existing
comment revisions; use ordinary import or merge for those changes.

The current comment row stores only current text. Edits, redactions, and
deletions record content-free audit events with actor, time, portable identity,
revision head, and ownership-override evidence. When a comment is changed,
legacy `commented` event payload columns on its issue are scrubbed because those
events did not reliably identify which comment body they copied. Event identity,
ordering, actor, time, and agent attribution remain intact. Portable-history
publication and replay sanitize legacy comment payloads too, including the
retained previous checkpoint; old checkpoint checksums are verified before
sanitization. Source receipts continue to describe the original imported file,
not a sanitized fiction about what was read.

An export that removes or replaces old comment text skips making a fresh
`.br_history` copy of that source generation. Existing Git history, peer clones,
backups, recovery files, and SQLite/WAL remnants are not erased by changing
current records. Revision digests are identity evidence, not encryption or
secure erasure. All machines must understand the revision protocol; an older
client or a manually stripped marker cannot provide its guarantees. Preserve
revision metadata and handle any required Git-history cleanup separately.

A terminal comment cannot be restored by editing. To resolve divergent active
edits during a privacy incident, explicitly redact or delete that identity and
synchronize its marker, then add a new comment with the reviewed replacement.
If pending peer edits stop automatic import before the command can run, inspect
the local comment ID with `--no-auto-import --allow-stale`, then use those same
flags with `--no-auto-flush` for the deliberate local redaction. Run an explicit
`sync --merge` afterward to join that marker with the peer's revisions.
Do not fabricate ancestry or use whole-issue force flags to discard one branch.

Ordinary import preserves exported close-policy bypass evidence. A new issue
keeps its bypass flag, reason, and fired gates. For a skipped issue, import can
adopt that evidence only when the stored issue and relations match the incoming
payload, including its closure state, and no local close metadata exists.
Existing local close metadata takes precedence for live issues, including a
recorded close without a bypass. Protected tombstones instead join compatible
historical evidence as described above. Deleting a closed issue retains its
closure attribution and bypass audit; reopening a live issue still clears the
attribution for its former close.

Import certifies a row as synchronized only when its resulting exported audit
also matches the source. A conflicting or missing source audit leaves the local
record intact, revokes its export certificate, and keeps the database marked
for flush. Audit comparison uses one transaction-scoped snapshot alongside
batched issue comparisons; repeated no-op imports do not rewrite audit rows or
unchanged certificates. Legacy `--reconcile` uses the same certification rules.
Token-bound `--reconcile-additive` accepts the typed close-audit fields emitted
by ordinary export, but retains its separate no-audit-mutation contract. The
original audit bytes remain part of the reviewed source witness; changing them
invalidates the apply token. Additive recovery neither creates close metadata
nor replays the source bypass flag, reason, or fired gates into local audit
records. Unknown fields, duplicate fields, and invalid audit field types are
still refused.

### Merge Guards

| Guard | What it prevents | Override |
|-------|-----------------|----------|
| **Both modified conflict** | Silently choosing between divergent SQLite and JSONL edits | `--force`, `--force-db`, `--force-jsonl` |
| **Delete vs modify conflict** | Silently deleting one side's edit | `--force`, `--force-db`, `--force-jsonl` |
| **Convergent creation conflict** | Silently choosing between independently created same-ID issues | `--force`, `--force-db`, `--force-jsonl` |
| **Ambiguous export anchor** | A differing external-only row with an older or equal timestamp silently undoing exported local work, or silently discarding a legitimate clock-skewed edit | `--force`, `--force-db`, `--force-jsonl` |
| **Missing external row** | Treating an issue absent from an older export as a deletion | `--force-jsonl`, or a supplied `--base` ancestor that holds the row |

The saved `beads.base.jsonl` is the last local export. It is not proof that the
incoming JSONL contains that export. A missing external row preserves the
local issue, including local modifications since the export. Tombstone expiry
does not change this rule: it only omits records already known to be deleted.
An explicit external tombstone remains a deletion, and local tombstones retain
their protection against resurrection under every resolution policy. Keeping
an absent local tombstone does not refresh its deletion time; normal export
retention still applies.

A caller that knows the real common ancestor can supply it with
`--merge --base <PATH>`. br reads that file and never runs Git to find it. It
follows the operator-path policy: `.git/` is always refused, a path inside
`.beads/` must pass the internal allowlist, and a path outside `.beads/`
needs `--allow-external-jsonl`. A missing file is an error rather than an
empty ancestor. Because the supplied ancestor is authoritative, the ordinary
three-way rules apply to it: a row it holds that the JSONL lacks is a
deletion, and an external-only change is merged without the ambiguity check
below. The anchor is still what the merge result replaces, and the supplied
file is never written.

When the local payload equals the anchor but a differing external payload's
`updated_at` does not advance beyond both the anchor and local timestamps,
the default merge reports `AmbiguousBase`. It applies no issue, relation, or
merge-note changes and leaves the input JSONL and anchor intact. This protects
both an old branch export and a real update made with a slower clock. The
explicit winner flags resolve that ambiguity using their normal policies;
`--force` chooses the newer timestamp and prefers local on a tie. A strictly
newer external-only revision remains eligible for normal merging. Changes on
both sides retain the existing conflict behavior, and comment revisions
are joined before comparing the remaining payload.

Resolution notes never move a retained issue's `updated_at` backwards, even
when its clock is ahead of the merging machine. The note and its audit event
record the actual merge time. A forced tombstone winner keeps its deletion
metadata without attempting to attach a comment to the deleted issue.

### Additive Reconciliation Guards

| Guard | What it prevents | Override |
|-------|------------------|----------|
| **Read-only default** | Accidental mutation while inspecting recovery scope | `--apply` after receipt review |
| **Exact-ID identity** | Merging unrelated rows that happen to share a content hash | **None** |
| **Database-only preservation** | JSONL set difference deleting local rows | **None** |
| **Event witness** | Recovery truncating or rewriting the audit log | **None** |
| **Timestamp conflict** | Unreviewed scalar drift or older JSONL overwriting newer SQLite | Exact `--resolve-source-id` only for the non-lifecycle scalar whitelist when JSONL is not older |
| **Tombstone protection** | Recovery resurrecting a deleted issue | **None** |
| **Relation identity** | Orphan/self dependencies, logical comment-payload changes, invalid metadata, or relation-owner mismatch | **None**; storage-local incoming comment surrogates are deterministically reallocated and witnessed |
| **Projected-cycle check** | Newly introducing a blocking or parent-child dependency cycle | **None** |
| **Source/database witness recheck** | Applying a plan after either side changed | **None** - regenerate the plan |

### Source Repository Path Migration Guards

| Guard | What it prevents | Override |
|-------|------------------|----------|
| **Read-only default** | Reconciliation or path rewriting before review | `--apply` with the exact reviewed plan token |
| **Canonical current target** | Retaining a stale home, temporary, or foreign checkout path | **None** |
| **Portable-name preservation** | Replacing `source_repo` with a machine-specific path | **None** |
| **Timestamp/tombstone rules** | Older JSONL clobbering newer SQLite, equal-timestamp drift, or resurrection | **None** |
| **Complete-generation witness** | Applying after DB or JSONL changed | **None** - regenerate the plan |
| **Commit-both recovery receipt** | An interruption leaving an unwitnessed DB/JSONL generation | **None** - the next migration/merge invocation resumes the pending receipt |

The migration operates independently of Git. Run `br vcs-status --json`
separately before applying when VCS state is part of the operator's review.

### Workspace write admission

Persistent database opens also acquire a shared opener lease. Exclusive
maintenance, including WAL recovery and index repair, excludes new readers;
an opener that cannot register within five seconds returns an error before
opening the engine. The sibling `.br-db-openers-<hash>.transition.lock`
serializes checkpoint upgrades while their shared registrations are still
held. Failed shared restoration retains that barrier until the engine closes.
These lock files use the same canonical database authority directory; they
do not widen the JSONL publication path allowlist.

The OS lock on `.beads/.write.lock` grants write authority. When contended,
writers publish locked registrations in `.beads/.write-waiters.lock/`; the
earliest live registration retries the authority lock. New callers inspect
the registrations before attempting the uncontended path. Registration and
polling share the original configured timeout, whose default remains 30 seconds.

Queue operations retain parent and file identity and refuse changed routes or
symlinks. An unlocked abandoned registration does not block writers. Unix
cleanup removes only the registration with the captured identity; Windows
uses the allocating handle's delete-on-close behavior. Observers preserve
abandoned files, and the queue directory is excluded by `br init`'s gitignore.

The queue does not authorize writes by itself or guarantee completion under
arbitrary scheduler or filesystem stalls. The original sustained-starvation
acceptance remains open; see the
[validation evidence](../CHANGELOG_RESEARCH.md#2026-09-09--ordered-workspace-waiters-and-native-windows-recovery).

---

## Using --force Safely

The `--force` flag bypasses export safety guards. Use it only when you understand the consequences:

```bash
# Safe: Export after intentionally clearing the database
br sync --flush-only --force

# Safe: Import after confirming JSONL is authoritative
br sync --import-only --force

# Safe: Merge after confirming the newer timestamp should win
br sync --merge --force
```

### Recovering a historical malformed record

Ordinary import rejects any invalid issue record. If a pre-existing tracked
JSONL is already malformed, use the explicit salvage flag:

```bash
br sync --import-only --skip-invalid-records --json
```

Salvage does not weaken the default parser. It retains exact original bytes in
a protected `.beads/.br_history/*pre-salvage*.jsonl` backup excluded from
automatic age/count rotation, reports every rejected line in robot output,
refuses when no valid record would remain, and still hard-fails on
merge-conflict markers. Explicit history pruning can still remove the backup.
The cleaned file is conditionally published under the same JSONL-family
authority used by normal sync and the import consumes that exact immutable
generation.

The recovery is additive and rejects `--force`, `--rebuild`, and
`--rename-prefix`. If the database preserves valid records absent from the
cleaned JSONL, the receipt reports `database_records_requiring_export` and sets
`needs_flush`. Review those rows, then run `br sync --merge` to restore full JSONL
coverage; a plain `br sync --flush-only` refuses to republish rows the imported
JSONL omitted.

**When to use --force:**
- After a deliberate database reset
- When JSONL is known to be authoritative
- During recovery from corruption
- During `--merge`, when timestamp-based conflict resolution is intentional

**When NOT to use --force:**
- Routinely (defeats the purpose of guards)
- Without understanding why a guard triggered
- When the error message is unclear

Use `--force-db` or `--force-jsonl` instead of `--force` when you want a specific
side of a merge conflict to win regardless of timestamps:

```bash
# Keep local SQLite changes for merge conflicts
br sync --merge --force-db

# Keep JSONL changes for merge conflicts
br sync --merge --force-jsonl
```

The merge base is `.beads/beads.base.jsonl`. A successful export, merge, or
clean certified import (exact `DB == JSONL` parity with zero dirty rows, zero
uncertified local wins, and zero omitted rows) updates that snapshot so future
`--merge` runs can distinguish local SQLite edits from JSONL edits.

`--force-db`, `--force-jsonl`, and `--force` are mutually exclusive during
`--merge`. They only resolve semantic merge conflicts; they do not bypass JSONL
syntax validation or unresolved git conflict markers.

---

## Rebuilding From JSONL

Use `--rebuild` only when JSONL is the source of truth and the SQLite database
should be made to match it:

```bash
br sync --import-only --rebuild
```

`--rebuild` is import-only. It is rejected with every non-import mode,
including `--flush-only`, `--merge`, `--status`, and `--witness`.
After importing JSONL, br removes database entries absent from JSONL and
preserves deletion tombstones when they are still needed for sync safety.

When rebuild is part of corruption recovery, br preserves the original database
family under `.beads/.br_recovery/` before creating the repaired database. These
artifacts are evidence for diagnosis; inspect them before pruning anything.

If `--rename-prefix` is combined with rebuild, imported IDs may be rewritten to
the configured prefix. In that mode, br skips set-difference orphan cleanup
because the original JSONL IDs no longer match the rewritten database IDs. If
open-time recovery already rebuilt the database before `--rename-prefix` could
apply, br reports a rerun command with the needed flags.

### Automatic recovery stops on preservation failures

Before ordinary commands rebuild a damaged database from JSONL, they snapshot
the local tombstones and dirty issues, including their labels, dependencies,
and comments. If these reads reveal an incomplete snapshot, automatic recovery
refuses with `SYNC_CONFLICT` (exit 6). This includes failed candidate
enumeration, unreadable or ambiguous issue rows, and unreadable relationship
sets or relationship values the issue model cannot represent.
An existing database that cannot be opened also requires explicit repair:
the JSONL alone cannot establish which local changes were never flushed.

The refusal happens before database replacement. The current database family
stays at its existing path; files retained by earlier recovery or sidecar
quarantine remain in the named `.br_recovery` directory. The diagnostic lists
the failed reads and affected issue IDs when known. These are preservation
shortfalls, not a count of lost changes. Retained bytes do not guarantee that
already unreadable state can be recovered.

Run `br doctor` to inspect the damage. If you choose to proceed with
best-effort repair, run `br doctor --repair` and review its preservation
warnings (`dirty_preservation_warnings` in `--json` output). Explicit repair
can restore readable local state and may use the JSONL copy of unreadable
relationships; inspect the retained files before accepting that result.

Database reconstruction and preservation are separate outcomes. A completed
JSONL rebuild reports `repaired: true`, but `verified` and `ok` are true only
when both `database_verified` and `preservation_verified` are true. Any
`dirty_preservation_warnings` or `history_preservation_warnings`, including
unresolved failures from earlier attempts, make `preservation_verified: false`
even when the rebuilt database passes its checks. A retained failed preservation
verdict remains disqualifying even without warning text. An unreadable snapshot
means preservation is unverified; it does not establish how many changes were
lost. Lossless restoration of unflushed changes continues to verify when those
restored rows await a later `br sync --flush-only`.

An unverified rebuild returns exit **2** (`fix_partial`), records the recovery
audit outcome as `verification_failed`, and writes a
`.br_recovery/<database>.<timestamp>.verification-failed.json` evidence marker.
The marker includes the independent verification results and the exact
preservation warnings. If marker persistence cannot be confirmed, the full
partial result still reports the warning evidence and backup paths, with
`recovery_failure_marker: null` and an explicit `recovery_failure_marker_error`.
That error does not establish whether the file write occurred. JSON mode emits
one complete repair result, with `ok: false`, `verified: false`, `exit_code: 2`,
and `code: "fix_partial"`;
no second error document is appended. Text mode identifies the incomplete
preservation and the marker path or persistence error without announcing a
verified repair. The post-repair workspace classification, its reliability
audit, and any written failure marker report incomplete preservation as `unsafe`
independently of the database verification result. Restoration or reference-cleanup
errors after replacement also retain a partial result. Counts describe confirmed
completed work; zero after an error does not prove that no rows changed. See the
[doctor JSON contract](CLI_REFERENCE.md#jsonl-rebuild-verification).

Later doctor inspections report unresolved preservation evidence as
`db.recovery_preservation`. Another repair is refused with exit **4** unless
`--allow-repeated-repair` is supplied. Inspect the retained evidence before
using that flag. When preservation evidence is the only error finding, an
allowed retry returns exit **2** with `repaired: false` and `verified: false`
without applying fixes or rebuilding. It keeps the existing marker and recovery
files. Other damage can still receive best-effort repair, but a clean snapshot
or successful local repair cannot establish that previously unreadable changes
survived. Earlier preservation failures therefore continue to prevent verified
success. Failed-recovery markers and their database family remain at their
retained locations regardless of age. Resolve the original preservation
shortfalls and preserve the incident evidence before manually retiring their
markers.

`--no-db` reads retained verification markers even though normal database
consistency checks are skipped. Repair in that mode refuses unresolved
preservation failures even with the repeat flag, because JSONL-only checks
cannot verify database preservation.

Ordinary commands retain their existing stdout and JSON result shapes.
Refused automatic recovery uses the existing structured error envelope in JSON mode;
the diagnostic is visible without enabling warning-level logging. The same
preservation gate applies to post-open anomaly recovery, failed startup
probes, and recovery after a command encounters database damage. Deferring
initial import does not authorize replacing an existing database:
`--skip-invalid-records` and `--rename-prefix` refuse with `SYNC_CONFLICT`
before replacement if that database cannot be read. They preserve its bytes
and the JSONL source, because valid source rows cannot prove that database-only
issues, event history, configuration, or operator records are expendable.
These import modes can initialize a genuinely missing database only when no
nonempty or unreadable orphaned WAL or rollback journal needs preservation.

Only `sync --import-only --rebuild` selects the separate, explicit
JSONL-authoritative startup replacement path. It is not a lossless schema
upgrade. If an already-open `--rebuild` command
delegates later corruption recovery to this shared recovery path, the same
preservation refusal applies; doctor remains the explicit best-effort repair
path. Reconstructing a genuinely missing database from JSONL remains
available when no nonempty or unreadable orphaned WAL or rollback journal
needs preservation. Empty data sidecars and derived engine sidecars do not
block that reconstruction. Doctor retains warnings about unreadable orphaned
state even when an earlier repair step quarantines its sidecars.

## Lossless Additive Recovery

Use additive reconciliation when valid JSONL contains rows missing from SQLite
but SQLite also contains rows or audit events that must not be discarded:

```bash
# Read-only plan with complete source/database witnesses
br sync --reconcile-additive --json

# Apply only the exact conflict-free plan that was reviewed
plan="$(br sync --reconcile-additive --robot)"
plan_sha256="$(printf '%s\n' "$plan" | jq -r .plan_sha256)"
br sync --reconcile-additive --apply \
  --expect-plan-sha256 "$plan_sha256" --robot
```

The dry-run opens the current-schema database read-only and does not take the
writer lock. Its v2 receipt includes an exact `plan_sha256`. The apply path
requires that token, takes `.beads/.write.lock`, rebuilds the identically
configured plan, and rejects a mismatch before mutation. It rechecks exact JSONL
bytes plus canonical content, size, mtime, issue payload, all relation rows,
events, close metadata, gate-result tables, config, dirty/export state, metadata,
SQLite schema/AUTOINCREMENT state, and independently projected derived caches.
Raw SQLite storage classes and semantic issue projections are separately
witnessed. Source and database health are rechecked inside the transaction
before commit.

The operation is deliberately additive: SQLite-only issues are retained and no
physical delete is available. Shared scalar drift is fail-closed except for a
narrowly defined monotonic closure. A reviewed operator may use
`--resolve-source-id` only for the documented non-lifecycle scalar whitelist,
and never when JSONL is older than SQLite. Relation drift and lifecycle or
tombstone transitions remain non-bypassable. The complete requested resolution
set, including inapplicable IDs, is part of the plan token. The operation never
writes the JSONL source, `.beads/beads.base.jsonl`, or a merge note. Preserved
SQLite-only state sets `needs_flush=true` rather than hiding divergence.

Use authoritative rebuild only when deleting SQLite-only state is intentional.
Additive reconciliation is the safer first recovery tool when both sides may
contain valuable evidence.

## Portable Source Repository Path Migration

Use the migration when valid SQLite and JSONL generations may each contain
valuable rows, but `source_repo_path` values came from another machine or
checkout:

```bash
# Read-only reconciliation and path-normalization plan
plan="$(br sync --migrate-source-repo-path --robot)"
plan_sha256="$(printf '%s\n' "$plan" | jq -r .plan_sha256)"

# Commit only the exact reviewed DB/JSONL generation
br sync --migrate-source-repo-path --apply \
  --expect-plan-sha256 "$plan_sha256" --robot
```

The plan imports JSONL-only rows, takes a strictly newer shared payload from
the newer side, preserves SQLite tombstones, and rejects equal-timestamp
semantic drift. Every surviving row receives the canonical directory that
contains the active `.beads/` folder in its database `source_repo_path`; the
portable `source_repo` display name is not derived from or replaced by that
path. `source_repo_path` is machine-local and never exported, so the published
JSONL carries no `source_repo_path` at all and legacy values are stripped.

Apply uses the same durable publication saga as three-way merge: the database
transaction records a hash-bound pending receipt, JSONL is conditionally
published from that exact database post-state, export bookkeeping and the base
snapshot are witnessed, and the receipt is cleared only after command-level
adoption. An interruption is therefore recoverable on the next migration or
merge invocation. This is a crash-recoverable commit-both protocol, not a claim
that SQLite and filesystem rename share one physical transaction.

---

## External JSONL Paths

By default, sync operates on `.beads/issues.jsonl`. To use a different path:

```bash
# Set via environment variable
export BEADS_JSONL=/path/to/issues.jsonl
br sync --flush-only --allow-external-jsonl
```

Paths outside `.beads/` require the explicit `--allow-external-jsonl` opt-in.

**Backups:** When exporting to a JSONL file that lives inside `.beads/` (including custom
`BEADS_JSONL` paths that still target `.beads/`), br creates timestamped backups in
`.beads/.br_history/` before overwriting.

**Safety notes:**
- External paths bypass the default confinement
- Symlinks pointing outside `.beads/` are rejected
- If import preflight rejects a path, it stops before opening or parsing that path
- Automatic flush validates the JSONL target before inspecting an existing file
- Startup auto-import and no-db prefix inference validate existing JSONL targets before hashing or reading them
- `br sync --allow-external-jsonl` carries that path policy through startup recovery, config loading, and no-db startup imports
- Paths are canonicalized before use

---

## Typical Workflow

### Starting a session
```bash
br sync --status           # Check if import is needed
br sync --import-only      # Import any JSONL changes
```

### Ending a session
```bash
br sync --flush-only       # Export DB changes to JSONL
git add .beads/            # Stage for commit (manual!)
git commit -m "Update issues"
```

### After pulling changes
```bash
git pull
br sync --import-only      # Import collaborators' changes
```

---

## Error Messages and What They Mean

### "Refusing to export empty database..."

**Cause**: Your database has 0 issues, but the JSONL file has existing issues.

**Fix**:
- Run `br sync --import-only` first to populate the database
- Or use `--force` if you intentionally want an empty export

### "Refusing to export stale database..."

**Cause**: The JSONL file contains issues that don't exist in your database.

**Fix**:
- Run `br sync --import-only` first to import the missing issues
- Or use `--force` if you intentionally want to lose those issues

### "Merge conflict markers detected..."

**Cause**: The JSONL file contains unresolved git merge conflicts.

**Fix**:
- Open the JSONL file and resolve the conflicts manually
- Look for `<<<<<<<`, `=======`, and `>>>>>>>` markers
- `--force` will NOT bypass this check

---

## Why These Guardrails Exist

### The Incident That Shaped br

The Go predecessor (`bd`) suffered a catastrophic failure where `bd sync` **deleted all repository source files**. This wasn't a theoretical risk—it actually happened, destroying irreplaceable work. The root cause was a sync operation that had too much authority: it could execute git commands, modify arbitrary files, and make irreversible changes without explicit confirmation.

This incident motivated every design decision in `br`'s safety model.

### Defense in Depth

`br` employs multiple layers of protection:

| Layer | Protection | Failure Mode Blocked |
|-------|------------|---------------------|
| **Explicit Git authority** | Only `--stage` and `--check` use Git during sync | Keeps automatic and ordinary DB/JSONL synchronization independent of Git |
| **Sync write allowlist** | Default writes stay in `.beads/`; external JSONL writes require opt-in | Prevents accidental modification of source code, configs, or system files |
| **Path validation** | Rejects `.git`, traversal (`../`), symlink escapes, and disallowed extensions | Blocks path injection attacks and symlink-based escapes |
| **Checked publication and transactions** | JSONL/base/manifest publication uses checked temporary replacement; database mutations use transactions and operation-specific rollback | Prevents partial publication and partial database mutation |
| **Safety guards** | Empty DB and stale DB guards require `--force` to override | Makes destructive operations explicit and intentional |

### Temporary files after interrupted exports

On Unix, exports write disposable data beside the destination using
`<target>.br-stage.<pid>.<attempt>.tmp`, for example
`issues.jsonl.br-stage.123.0.tmp` or `beads.base.jsonl.br-stage.123.0.tmp`.
The prefix includes the complete destination filename, so exports to different
targets do not share a cleanup namespace. The numeric fields use canonical
decimal spelling: a positive process ID and a nonnegative attempt, each within
the `u32` range. The `.br-stage.<pid>.<attempt>.tmp` suffix is reserved for
disposable artifacts; Unix publication refuses a destination with that suffix.

Ordinary write failures and successful no-op paths attempt to remove their
exact owned staging file. A forced process termination cannot run that cleanup.
The next export that allocates a stage for the same target attempts to reclaim
leftover stages while holding that target's write authority. It also requires
a nonblocking exclusive lock on the candidate file and verifies its identity
through the retained parent directory. Cleanup skips symlinks, directories,
multiply linked files, locked files, malformed names, and entries whose
ownership cannot be established. These ownership or lock uncertainties leave
the file untouched. If removal succeeds but the subsequent directory sync
fails, removal durability is uncertain and the file may reappear after a
system crash. Age or a dead-looking PID alone never authorizes deletion.
Read-only commands do not perform this export cleanup.

A complete candidate can become recovery evidence. Full exports, base
snapshots, and JSONL salvage therefore move a synced candidate to a retained
numeric name such as `issues.jsonl.<number>.tmp` before retention-sensitive
validation or conditional publication. The move does not replace an existing
file, and the parent directory is synced before publication can exchange the
old live generation into that name. A failed durable transition prevents
publication. Incremental exports use a plain rename, which cannot leave the
old live generation at the disposable staging name.

On filesystems that reject flagged renames, promotion can use a no-clobber
hard link followed by removal of the staging name. An interruption between
those operations can leave both names linked to the same candidate. Automatic
cleanup skips that multiply linked inode, preserving both names for inspection.

Automatic export cleanup never removes legacy numeric temporary files or
promoted recovery candidates. They can contain a rejected candidate or a
displaced generation needed to inspect a publication failure, even when the
writer has exited. Existing accumulated numeric files therefore still require
inspection; this change does not classify them as garbage. Windows uses the
existing numeric names and conservative retention on errors. The Unix stage
reaper and exact owned-file cleanup are unavailable there because the current
implementation lacks exact handle-relative removal.

### Shared filesystems and JSONL exchange

Before replacing an existing JSONL generation on Linux or macOS, publication
tests exchange-rename behavior on two disposable files created through the
already-retained parent directory handle. Some shared mounts, including the
observed Docker Desktop macOS bind mount, report a successful exchange while
performing an ordinary replacement. That behavior now causes an early refusal:
the output and publication candidate remain unchanged, and remaining probes
are retained beside the output for that failed operation. Unix probes use the
disposable staging namespace above and can be reclaimed by a later export;
they never contain a published JSONL generation.
Use the native host filesystem or a native Linux volume for publication on
affected installations.

A filesystem that explicitly rejects exchange still uses the existing
witness-checked plain-rename fallback under held write authority, recorded as
`replace-under-authority` in the publication receipt. Probe identities must
remain unchanged before that fallback is admitted. Successful exchange probes
do not replace the live-generation witnesses, retained-parent checks, or
durability checks. Probes are cleaned up only through their pinned names after
exact identity verification; a substituted parent route cannot redirect them.

### How Tests Enforce Safety

The safety model is backed by an extensive test suite that ensures these guarantees cannot regress:

- **Path guard unit tests** (`sync::path::tests`): 22 tests verify that traversal attempts, external paths, and disallowed file types are rejected
- **File tree snapshot tests** (`e2e_sync_git_safety.rs`): Integration tests take complete snapshots of the directory tree before and after sync, verifying that only `.beads/issues.jsonl` and related files are touched
- **Authority sentinel matrix** (`e2e_every_sync_mode_has_zero_git_authority_and_zero_git_mutation`): database/JSONL sync operations and distinct option branches run with a fake `git` first on `PATH`, detecting ordinary executable-name dispatch; every invocation compares the complete `.git` tree byte-for-byte with no exceptions. Separate selective-export tests exercise index publication and validation against real Git repositories.
- **Fail-closed source validation** (`SyncSafetyValidator::validate_no_git_authority_in_sync_sources`): recursively scans both `src/sync/**/*.rs` and `src/cli/commands/sync.rs`, rejecting subprocess construction, inclusion escape hatches, Git libraries, process-capable CLI delegation, missing/unreadable/non-UTF-8 paths, symlinks, and unsupported special filesystem entries; a parsed Cargo-manifest check rejects direct normal and target-runtime Git-library edges, while `cargo tree -e normal` is the separate transitive runtime-closure gate
- **Atomic write tests** (`e2e_sync_failure_injection.rs`): Tests inject failures mid-export to verify the original file is preserved
- **Conflict marker tests**: Import preflight tests verify that merge conflicts are detected and rejected

### How Logging Aids Diagnosis

When sync operations occur, structured logging records safety-critical decisions:

```bash
# Enable verbose logging to see safety checks
br sync --flush-only -v
br sync --flush-only -vv  # Even more detail
```

Key logged events:
- Path validation results (allowed/rejected with reason)
- Conflict marker scan results
- Export guard trigger events (empty DB, stale DB)
- Atomic write operations (temp file creation, rename)

If a safety guard triggers unexpectedly, the verbose log will show exactly why.

### The Core Guarantee

With default `.beads/` paths, database/JSONL sync is constrained to its storage
allowlist and has no intended process, Git-library, or CLI-adapter authority.
External JSONL access requires explicit opt-in.

This is defense-in-depth regression evidence, not a proof against arbitrary
future code outside the inspected boundary or a compromised absolute-path
executable. The maintained evidence consists of:

1. Path validation that rejects `.git` and confines default writes to the sync
   allowlist.
2. A fail-closed static scan of the complete declared sync source boundary and
   direct normal/target runtime dependency declarations, plus a strict
   `cargo tree -e normal` review for the resolved transitive runtime closure.
3. A Unix runtime PATH sentinel plus byte-exact `.git` snapshot matrix over
   supported sync branches.

---

## Further Reading

For technical details, see:
- `.beads/SYNC_THREAT_MODEL.md` - Incident analysis and failure scenarios
- `.beads/SYNC_SAFETY_INVARIANTS.md` - Testable safety invariants
- `.beads/SYNC_CLI_FLAG_SEMANTICS.md` - Flag matrix and opt-in rules

---

*This document is part of the br safety hardening initiative.*

## Portable workflow history

`issues.jsonl` remains the classic issue-interchange payload. Beads Rust also
publishes `issues.history.jsonl` beside it for database-only workflow evidence:
audit events, scoped/current gate verdicts, close metadata, and capacity
occupancy/exemption history.

Each checkpoint is checksummed, uses per-issue sequence numbers rather than
SQLite row ids, and binds every issue's evidence to that issue's anchor: its
id, status, creation time and update time. Evidence is only ever replayed onto,
or carried forward for, a row at the anchor it describes. Ephemeral issues and
wisps, which the JSONL export leaves out, keep their evidence local too.

`br sync --import-only`, `--force` rebuilds, a fresh clone or deleted-database
rebuild, and no-DB mode replay the companion after importing. A damaged
companion (malformed, failing its checksum, or not a regular file) stops the
import before anything changes; restore it from version control, or move it
aside to re-enroll. A companion that merely does not describe the incoming rows
is not an error. Replay then works issue by issue and remaps gate status
revisions to the local event ids:

- A row import kept at its local revision, such as one the workflow policy
  protected (GitHub #540), keeps its own evidence; the peer's is not attached.
- An applied row the companion does not describe gets no evidence, and the
  tracker records a durable coverage warning.
- Evidence that extends this database's is appended. When two clones recorded
  diverging evidence for the same revision, neither is chosen: this database
  keeps its own, and a coverage warning says so.

Repeated replay is idempotent. The automatic import that ordinary commands run
does not replay history; the next publication still carries forward evidence
the companion already held for an issue that has not changed here.

Every export publishes the companion: `br sync --flush-only`, no-DB mode, and
the automatic export after each mutating command (CLI or MCP). Publication
writes the history generation before `issues.jsonl` and keeps a second
generation describing the `issues.jsonl` already on disk, so an interruption
between the two writes leaves the old issue generation paired with its
history. The same generation keeps describing a peer's row that an
incremental export leaves in place while it is still pending import. For
trackers that predate this format, the first companion marks the evidence it
could not find as incomplete: missing historical evidence is reported and is
never fabricated.

Git synchronization should track `issues.jsonl` and `issues.history.jsonl`
together. The companion is rewritten on every export, so concurrent work in
two clones usually conflicts in it even when `issues.jsonl` merges cleanly.
Resolve such a conflict by taking either side's file whole, never by
committing conflict markers (a damaged companion stops explicit imports,
rebuilds and exports). Rows that only the discarded side described are then
imported without their evidence and recorded as a coverage gap. When the
companion is absent, or does not describe a row, Beads Rust records a
coverage warning in the database (`portable_history_warnings` metadata; also
logged with `-v`) instead of presenting the reconstructed database as a
complete audit record.
