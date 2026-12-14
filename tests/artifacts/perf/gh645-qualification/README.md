# GH #645 corrective-release qualification

**Decision: NO-GO. The released defect is reproduced, but no corrective binary
has completed compilation or runtime qualification.** Do not publish, tag,
bump versions, close #645, or describe the candidate as faster on the strength
of this evidence pack.

Qualification date: **2026-12-13, America/New_York**. Tracking bead:
**`beads_rust-4t4`**, P1, `in_progress`, external reference `gh-645`.

## Confirmed defect

[GitHub #645](https://github.com/Dicklesworthstone/beads_rust/issues/645)
reports that the v0.7.6 comment query scans the entire comments table for each
requested issue. The actual released GNU and musl executables reproduce its
100,000-comment result exactly:

| Binary | Comment rows in store | Rows returned | Executed opcodes | Actual opened cursor |
|---|---:|---:|---:|---|
| Official v0.7.6 Linux GNU x86_64 | 100,000 | 50 | 500,859 | `comments`, root 54 |
| Official v0.7.6 Linux musl x86_64 | 100,000 | 50 | 500,859 | `comments`, root 54 |

Neither execution opens `idx_comments_issue`, whose root is 5074. The debug
trace contains earlier planner messages suggesting indexed access; those
messages are not proof of the executed access path. The table-only execution
and opcode count establish the reported problem directly.

The fixture has 2,000 issues, 50 comments per issue and 1,500-byte comment
bodies, with the unchanged schema of genuine v0.7.6. It was seeded with stock
SQLite after the full-size **CLI import** was killed. It is therefore evidence
of the released **read-path defect**, not a successful 100,000-comment import
or complete release qualification. Physical layout differs from the issue's
fixture: this database is 375,758,848 bytes. No private user data was used.

Both binaries returned the expected payload. All four diagnostic invocations
left the database and JSONL byte-identical, with no WAL frames or journal.
Diagnostic runs enabled verbose engine logging; their timings are not a
performance acceptance result. Exact hashes, cursor excerpts and scope limits
are in [baseline-read-proof.json](baseline-read-proof.json). The reproducible
procedure is in [REPRODUCTION.md](REPRODUCTION.md) and
[reproduce.py](reproduce.py).

## Release options and their risks

### Current main

The audited production source was
[`ce6872c9f2ff188e19338cafca3b0ecf876250fe`](https://github.com/Dicklesworthstone/beads_rust/commit/ce6872c9f2ff188e19338cafca3b0ecf876250fe).
Its lockfile contains the uniform FrankenSQLite 0.5.1 family and Asupersync
0.6.2. The upstream
[`b991b3752` equality-plus-ORDER-BY correction](https://github.com/Dicklesworthstone/frankensqlite/commit/b991b3752a184031e6b908e85f508934e1c884a6)
is already in that engine. Reapplying a query workaround to main is unnecessary.

Main is also schema 21, whereas released v0.7.6 is schema 19. It includes
substantial migration, preservation and recovery changes. The open P0
`beads_rust-zh3` (#585) and P1 `beads_rust-22s` (#619) explicitly retain
candidate runtime/compiler obligations. A source pin or old CI result cannot
qualify those changes. This session dispatched no GitHub Actions.

### Dependency-only v0.7.x backport

There is no published 0.4.11 facade/core/VDBE family between 0.4.10 and
0.4.12. The official sparse registry contains a VFS-only 0.4.11 entry, which
cannot supply a VDBE planner fix. The checked registry entries and checksums
are retained in [engine-release-availability.json](engine-release-availability.json).

Do not select 0.4.12 merely because it carries the planner fix.
[GH #561](https://github.com/Dicklesworthstone/beads_rust/issues/561) documents
the failed qualification and reverted pin: with a zero-byte WAL and absent
shared-memory sidecar, ordinary reads/writes refuse admission and the protected
recovery workflow also refuses the engine's header change. The existing torn-WAL
and doctor regressions must pass before such a bump is eligible.

### Narrow v0.7.6-based alternative

[v076-comment-lookup-final-candidate.patch](v076-comment-lookup-final-candidate.patch)
applies to the exact released source
[`ad4212f562ca59864946b8620c1361f0933ee4a8`](https://github.com/Dicklesworthstone/beads_rust/commit/ad4212f562ca59864946b8620c1361f0933ee4a8).
It changes only `src/storage/sqlite.rs`; engine pins, lockfile, schema,
toolchain, package version and recovery policy are unchanged. It is retained
as a reviewed candidate, **not applied to current main and not runtime-tested**.

The candidate queries `WHERE issue_id = ? LIMIT -1`, then sorts the matching
raw rows by timestamp and numeric comment ID before the existing row parser.
Source review of the exact 0.4.10 engine confirms that this permits ordinary
index-equality lowering without the problematic ORDER BY plan. The unlimited
limit also excludes the separate prepared-equality path that can hydrate the
whole store on writable handles. This is a narrowly scoped containment, not
a general #619 correction.

The sort deliberately preserves SQL semantics. Sorting parsed UTC timestamps
would change the order of accepted timestamp spellings. For non-ASCII timestamp
keys, the patch reads the database encoding and uses the engine's
`cmp_binary_in` comparator; plain UTF-8 comparison would differ from UTF-16LE
BINARY order. Added regressions cover real UTF-8/UTF-16LE/UTF-16BE files,
storage classes, timestamp ties, first invalid-timestamp errors, and measured
page accesses on actual read-only and writable handles.

The relevant exact-engine sources are the
[prepared-path exclusion](https://github.com/Dicklesworthstone/frankensqlite/blob/92aeb2b9762f2f38154fde74c4055959c6ebe294/crates/fsqlite-core/src/connection.rs#L50396-L50410),
[hydration eligibility](https://github.com/Dicklesworthstone/frankensqlite/blob/92aeb2b9762f2f38154fde74c4055959c6ebe294/crates/fsqlite-core/src/connection.rs#L30247-L30291),
[index-equality lowering](https://github.com/Dicklesworthstone/frankensqlite/blob/92aeb2b9762f2f38154fde74c4055959c6ebe294/crates/fsqlite-vdbe/src/codegen.rs#L4638-L4666),
[negative-limit execution](https://github.com/Dicklesworthstone/frankensqlite/blob/92aeb2b9762f2f38154fde74c4055959c6ebe294/crates/fsqlite-vdbe/src/engine.rs#L14170-L14185),
and [encoding-aware comparison](https://github.com/Dicklesworthstone/frankensqlite/blob/92aeb2b9762f2f38154fde74c4055959c6ebe294/crates/fsqlite-types/src/value.rs#L2028-L2039).
Two source reviews found no remaining concrete defect. Those reviews do not
establish that the patch compiles or that its performance assertions pass.

Patch SHA-256:
`fa8bf6e2d038f64e1ffe60ff8a65cec649bdf11470feaa572dd1eb9814b4a830`.

## What this session delivered and checked

Two direct-main commits add reusable qualification rather than an unsupported
release claim:

- [`7d4a100`](https://github.com/Dicklesworthstone/beads_rust/commit/7d4a100c0f5201d8b555e45eff4198c45887286e):
  `scripts/bench_comments_645.py`, an interleaved baseline/candidate CLI harness
  for single show, comments list and 20-issue show under normal sync settings.
  It validates exact results, all stored issue/comment payloads, independent
  private-copy integrity/foreign keys and before/after table digests. Native
  per-child usage receipts avoid inherited parent-RSS measurement errors.
- [`1d5dd96`](https://github.com/Dicklesworthstone/beads_rust/commit/1d5dd96c3979383cb96e0d93fe6a5cc29e674f6e):
  storage regressions inspect the actual production query's bytecode and
  measure pager accesses against an index-free scan control; a CLI regression
  covers comment scope, empty output, timestamp/ID ties and multi-issue order.
  **These Rust regressions have not executed.**

Completed validation is deliberately separated from pending gates:

| Check | Outcome and limit |
|---|---|
| Released 100,000-comment read reproduction | Confirmed on official GNU and musl binaries; exact 500,859-opcode result |
| Identical-binary CLI harness controls | Completed at 20 issues / 1,000 comments and 200 issues / 10,000 comments; validates instrumentation and preservation, not a correction |
| Payload/issue corruption and timeout controls | Rejected the expected malformed or incomplete results |
| Full-size identical-binary CLI import | Failed: exit 137 / SIGKILL, 2,436,182,016-byte peak RSS, about 23 s wall; no full-size CLI-import pass |
| Existing Python engine-family gate | 9 tests passed |
| Main/candidate formatting and whitespace | Passed |
| Candidate patch applicability | Passed against the untouched v0.7.6 index |
| Main all-target compilation | Blocked in dependency compilation; no application diagnostic |
| Main or narrow release binary | No successful build; no candidate executable |
| Rust regressions, Clippy, candidate timing | Not completed |
| Recovery, migration, concurrency and platform release gates | Not completed |

[cli-controls.json](cli-controls.json) preserves the completed controls and
failed import receipts. Identical-binary timing was noisy on the shared host;
no speedup or calibrated acceptance threshold is claimed.

Five build attempts used the pinned `nightly-2026-08-31` toolchain and locked
dependencies. Main's three attempts stopped in Asupersync 0.6.2; the narrow
candidate's attempts stopped in Jiff 0.2.35 and Asupersync 0.5.0. The final
attempt used one Cargo job and one compiler frontend/backend worker. All
returned exit 101 with a rustc SIGKILL before compiling `br`. RCH was unavailable.
Shared-host memory and filesystem pressure were observed; a SIGKILL alone does
not establish its kernel cause. Exact commands, decisive diagnostics and log
hashes are in [build-attempts.json](build-attempts.json). These failures are
neither passing source checks nor evidence of a Rust source defect.

## Required before changing the verdict

Freeze one candidate and its lockfile on a sufficiently provisioned build
worker. Preserve all failed receipts and use the repository's approved release
workflow; the standing instruction not to enable/dispatch Actions remains.

1. Complete locked all-target checking, denied-warning Clippy and a release
   build. Match the official baseline's release optimization level **3**;
   the manifest's default `z` profile is not the same comparison. Record the
   exact source, lockfile, toolchain, flags, target and binary hashes.
2. Execute the `regression_645` library tests and the comment CLI suite. On
   main, include `total_order_645`. On the narrow patch, require all four new
   storage regressions, including UTF-16 ordering and actual page-access
   controls. Do not substitute EXPLAIN text for executed access evidence.
3. Run `scripts/bench_comments_645.py` with distinct official GNU baseline and
   candidate binaries at both default sizes (200 and 2,000 issues). Require
   successful import, exact ordered output, full payload preservation and
   integrity, then inspect interleaved CPU/wall/RSS and actual executed index
   access. Keep normal synchronization enabled. Also validate a private copy
   of a representative real migrated family; the synthetic fixture does not
   replace it.
4. Complete the library, model-based, multiprocess linearizability, torn-WAL,
   doctor/recovery and observational-read suites. If shipping main, run the
   retained genuine schema-19 upgrade fixtures through reviewed plan/apply/
   undo, including `official_v076_refuses_upgraded_schema_and_reads_guarded_undo`
   with the recorded official `BR_V076_BINARY`.
5. Satisfy the retained-family stress and preservation requirements in
   [ENGINE_OPERATING_MODEL.md](../../../../docs/reliability/ENGINE_OPERATING_MODEL.md):
   8 writers for 60 s and 90 s, integrity, DB == JSONL, no new recovery artifacts
   or corruption signatures, and clean observational-read/sidecar doctor
   checks. Complete the established platform/package/native-canary checks
   before publishing artifacts, checksums and signatures.

The benchmark intentionally always reports `release_qualified: false`; a clean
benchmark is one input to this decision, not a release authorization. Keep
`beads_rust-4t4` open until actual corrective-build results and the applicable
preservation/release gates support changing the verdict.
