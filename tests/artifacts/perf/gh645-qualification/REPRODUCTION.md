# GH #645: released-binary comment lookup evidence

These receipts reproduce the **read-path defect in the released v0.7.6
binaries**. They are not candidate performance measurements, CLI-import
qualification, or release approval.

## Observed execution

On a synthetic 2,000-issue database containing 100,000 comments, both official
Linux x86_64 binaries execute the `get_comments` query with **500,859 opcodes
to return 50 rows**. The executed program opens only the comments table
cursor. It does not open the existing `idx_comments_issue` index cursor.

| Asset | Comment program | Executed opcodes | Returned rows | Opened root | Index root opened |
|---|---:|---:|---:|---:|---|
| GNU | 21 | 500,859 | 50 | 54 (`comments`) | No; index root is 5074 |
| musl | 21 | 500,859 | 50 | 54 (`comments`) | No; index root is 5074 |

This count matches the synthetic case in
[issue #645](https://github.com/Dicklesworthstone/beads_rust/issues/645).
Earlier planner-intent logs say `index_equality` and `honor_mode=honored`.
The proof here uses the subsequently executed program and its actual cursor
opens, rather than those planner-intent messages.

`baseline-read-proof.json` binds these observations to exact executable,
archive, source-lockfile, database, JSONL and complete-log hashes. It retains
the program's begin/end messages and the table-cursor line. The source tag is
`v0.7.6`, annotated tag object
`0cef79b3b35479d9c2a7bf4c7b762b781344bddf`, resolving to commit
`ad4212f562ca59864946b8620c1361f0933ee4a8`. Its lockfile resolves the
FrankenSQLite family to 0.4.10.

## Fixture and limits

The full-size read fixture was **seeded with stock SQLite 3.53.1** into a copy
of a genuine schema-19 database previously initialized and imported through
the official v0.7.6 CLI at 200 issues / 10,000 comments. SQLite added the
remaining 1,800 issues and 90,000 comments. The schema DDL was preserved.
Each issue has 50 comments of exactly 1,500 bytes, with equal timestamps and
descending input IDs within each issue. The JSONL and its freshness/row
receipts describe the actual seeded rows. Issue content hashes follow
v0.7.6's length-prefixed hash algorithm, checked against all 200 CLI-imported
source rows before adding new rows.

Every issue's expected fields and every comment's identity, owner, body,
timestamp and order were independently checked through a **private database
copy**. All four default `show` commands (GNU and musl, info and debug
logging) returned the exact requested issue and comments. The original
database and JSONL bytes were identical after the reads; no WAL frames or
rollback journal remained. No second full database copy was needed for that
unchanged-byte check.

The database is 375,758,848 bytes. Its layout differs from the issue's
approximately 213 MB example; this fixture reverses comment insertion
within each issue. The query count, comment size and returned-row count
match; this is not a claim of an identical physical database or measured
latency. Logging and concurrent host work materially affect timings.

## Completed CLI controls and failed full-size import

`cli-controls.json` records only already executed controls:

- The revised harness passed a real GNU-v0.7.6 versus itself A/A smoke at
  20 issues / 1,000 comments: 26 commands, 18 sample rows including six
  warmups, and 12 measured rows.
- The full A/A campaign completed the 200-issue / 10,000-comment pair:
  24 sample rows including six warmups and 18 measured rows. All default
  `show1`, `comments-list` and `show20` payload checks passed. Supplemental
  independent checks covered every issue and comment in both before/after
  copies after strengthening the stored-issue oracle.
- The first 2,000-issue / 100,000-comment **CLI import failed** with signal 9,
  exit 137, after 22.98 seconds and peak RSS 2,436,182,016 bytes. The fixed
  600-second timeout was not reached. The process supplied no stderr
  diagnostic, so the receipt records SIGKILL without claiming a proven cause.
- Payload, timeout and unselected stored-title negative controls were
  rejected. The title control is on `probe-00005`, which is absent from the
  200-issue timing workloads.

The full CLI-import campaign remains failed. The separately seeded read
fixture does not convert that result into a pass. Identical-binary A/A ratios
are measurement controls, not speedups; the first small A/A run was very noisy
during compilation.

## Reproduce the read-path proof

Requirements: Linux x86_64, Python 3.11+, a C11 compiler, this checkout, and
the **official** v0.7.6 GNU and musl executables. Verify the release archive
sidecars; exact archive and executable hashes are in `baseline-read-proof.json`.
No Rust compilation or candidate binary is required. Use new output
directories and allow several GiB for fixtures, private copies, and verbose
logs. The recipe retains its outputs and performs no cleanup.

First create the genuine 200-issue CLI-imported source fixture. Substitute
absolute executable and output paths:

```sh
python3 scripts/bench_comments_645.py \
  --baseline /absolute/gnu/br \
  --baseline-source ad4212f562ca59864946b8620c1361f0933ee4a8 \
  --baseline-build 'official v0.7.6 GNU x86_64' \
  --candidate /absolute/gnu/br \
  --candidate-source ad4212f562ca59864946b8620c1361f0933ee4a8 \
  --candidate-build 'official v0.7.6 GNU x86_64' \
  --comparison-kind calibration --sizes 200 --repeats 3 --warmups 1 \
  --output /absolute/new-cli-seed

python3 tests/artifacts/perf/gh645-qualification/reproduce.py \
  --seed-workspace /absolute/new-cli-seed/n200/baseline/workspace \
  --gnu /absolute/gnu/br --musl /absolute/musl/br \
  --output /absolute/new-read-reproduction
```

`reproduce.py` packages the seeding and diagnostic steps used for these
receipts. It creates a new workspace, checks the input hashes/schema/counts,
streams the same deterministic corpus, seeds only the private copy, validates
all data, then captures both binaries' info/debug executions and cursor proof.
It refuses different binaries, an unexpected source fixture, changed schema,
unexpected query execution, command failure, or changed data. The packaged
script was syntax checked; the equivalent recorded steps were executed in
this session. It was not rerun as a second full-size campaign.

Fresh runs will have different database/metadata/log hashes, timestamps and
possibly root page or program numbers. Those are captured, not assumed.
The recorded canonical JSONL hash is deterministic for this corpus. The
published defect's characteristic is 500,859 executed opcodes for 50 returned
comments and a table-only cursor in the actual comment program.

## Retention

The compact receipts are tracked here. Large raw files are deliberately not
checked in. At capture time, the full read fixture/logs were under
`/tmp/br-645-read-reproduction`, and CLI controls were under the session's
`qualification/` directory. Those local paths are transient; the recipe and
content hashes provide the reproducible record. This evidence does not claim
that those temporary files are permanently available.
