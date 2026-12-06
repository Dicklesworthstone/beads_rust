# Missing SHM with committed WAL frames (GH #562)

A missing shared-memory index is not evidence that the write-ahead log is
expendable. The WAL may contain the only copy of committed changes, and
[GH #556](https://github.com/Dicklesworthstone/beads_rust/issues/556) forbids
discarding it or rebuilding the database from JSONL.

Since [GH #507](https://github.com/Dicklesworthstone/beads_rust/issues/507)'s
contract was restored, br recovers such an index itself: writable admission
and `doctor migrate-schema recover` copy the family privately, rebuild the
index there from the committed frames, verify that it exposes exactly those
frames, and publish only that index. The main file and the WAL keep every
byte. Recovery still refuses, with `SYNC_CONFLICT` and nothing changed, while
another br process has the database open, and when the WAL holds damage that
cannot be told apart from lost committed frames. The procedure below remains
for those cases and for families br cannot open.

## Packaged recovery companion

`br-wal-recover` embeds the same reviewed helper into a separate Cargo binary,
so it does not need a source checkout or a sqlite3 shell at runtime. Install
the target from an updated checkout:

```sh
cargo install --path . --locked --bin br-wal-recover
```

The runtime still requires **Python 3.10+ with its standard sqlite3 module on
64-bit Linux**. This is not a Rust-only recovery engine. Existing released br
archives are not changed by adding this source-install target. `cargo run`
still selects `br`; the companion is selected explicitly with `--bin`.
FTS5/RTree and fully shadowed-rowid schemas additionally require Python 3.11+
with SQLite serialization support, as described under page-image verification.

With all database users stopped, rehearse on a disposable family copy first:

```sh
br-wal-recover \
  --db '/absolute/path/to/selected-copy.db' \
  --output '/absolute/path/to/new-copy-evidence'
```

The default only produces a verified standalone database and its evidence.
After qualifying the binary and the original family, an explicit restoration
uses a different, nonexistent evidence directory:

```sh
br-wal-recover \
  --db '/absolute/path/to/selected.db' \
  --output '/absolute/path/to/new-index-evidence' \
  --restore-shm
```

The eligibility, exclusion, validation and evidence rules in the following
sections apply unchanged. An existing SHM is never replaced, even when empty
or short. Neither mode rewrites or checkpoints the source main/WAL. All
successes emit JSON; a failed or interrupted restoration may already have
installed its verified SHM, so retain evidence and do not delete it to retry.

The launcher opens no database, discovers no workspace, and acquires no
parent-side lease. Explicit path arguments are forwarded without a shell or
lossy string conversion. Isolated Python startup (`-I -S`) ignores Python
environment injection and sitecustomize hooks. On supported hosts, exec
replaces the launcher rather than creating a waiting parent, preserving the
recovery process's exit status and direct signal delivery. Missing Python or
an unsupported platform is a prelaunch failure; help remains available.

This is a **separate companion command**, not a new `br doctor migrate-schema
recover --output` subcommand or automatic startup recovery. The ordinary
`br` executable, FrankenSQLite dependency family and #556 guards are unchanged.

### Companion qualification

```sh
python3 tests/e2e_scripts/test_packaged_wal_recovery.py --payload-only
cargo test --locked --bin br-wal-recover
python3 tests/e2e_scripts/test_packaged_wal_recovery.py \
  --recovery-binary '/absolute/path/to/installed/br-wal-recover' \
  --br '/absolute/path/to/br'
```

The ten payload-mode tests passed on Linux with SQLite 3.46.1. They execute
the embedded launch recipe against real WAL-only commits, preserving source
bytes and identities, restoring only missing SHM, refusing readers and unsafe
inputs, and resisting Python/workspace environment injection. **They do not
execute a Rust binary.** Five Rust argument/parser tests are also present.

Binary mode copies the actual executable away from the checkout and requires
both recovery modes to work there. It adds missing-Python/help boundaries;
`--br` adds real tracker read/write/read checks and requires br to consume a
restored index before any stock source reader can repair it. There is no
payload fallback when an executable is absent. CI checks source-package
inclusion, installs the actual Cargo target, and invokes these native modes.
Cargo, Clippy, rustfmt, installation and native execution were unavailable in
the editing environment; these qualifications remain pending, not passed.

## Recover into a new database without changing the original

From a repository checkout, on 64-bit Linux with Python 3.10+ and its stock
`sqlite3` module:

```sh
python3 scripts/recover_orphaned_wal.py \
  --db '/absolute/path/to/selected.db' \
  --output '/absolute/path/to/new-recovery-directory'
```

Stop all br and external SQLite users first. The tool obtains both br's
inode-authority byte and SQLite's main-file lock range, nonblocking, and
retains them throughout capture and verification. No source database is
opened through SQLite, written, checkpointed, renamed, deleted, or chmodded.
A write-capable main-file descriptor is necessary for the exclusive OFD lock,
not for writing database bytes. Inputs must be regular single-link files.
Source directory ancestry must be trusted; advisory locks do not defend
against hostile software deliberately ignoring the lock protocol.

The output directory must not exist. A successful exit emits a JSON receipt
naming `<output>/beads.db`, a standalone reconstructed database with the last
committed WAL page images already in its main file. This is a functional
copy-recovery path, **not automatic in-place repair and not a new br backend**.
The runtime backend remains FrankenSQLite. Python's stock SQLite is used only
as an independent verifier on private copies; no sqlite3 shell is invoked.

The implementation validates the entire WAL's header, salts, chained
checksums, page sizes/numbers, frame boundaries and final commit. It refuses
corrupt, partial, old-generation or uncommitted tails rather than silently
salvaging a valid prefix. It independently reads a private main-plus-WAL copy
with stock SQLite and requires both integrity checks and equality of schema,
typed table data, accessible hidden rowids, user version and application ID.
A main-only copy that is structurally valid but lacks the WAL commit fails.
FTS5/RTree and fully shadowed-rowid schemas use the page-image verification
below. Other virtual modules, nonempty rollback/migration state, and unknown
`database-name-*` sidecars still require separate engine review.

The default `--max-bytes` is 1073741824 (1 GiB) per input family component and
for the recovered database; an explicit larger value is possible. Allow space
for the preserved family, independent oracle, and recovered image. Capture and
publication retain private permissions (directories 0700, files owner-only).
The tool does not copy workspace configuration, JSONL, or policy files.

`before/` preserves every recognized source family component, including
certificates and namespace records. These engine-specific sidecars are not
interpreted, transferred to the new database identity, or used as proof of
classic-WAL validity. `prepared.json` and `verified.json` retain raw hashes,
file identities/metadata, and logical witnesses. `complete.json` records a
finished recovery. Publication uses Linux `RENAME_NOREPLACE`, not a replacing
rename, and synchronizes files/directories. Existing outputs are never
clobbered, including a competing entry appearing during recovery.

On refusal, disk failure, or interruption, leave any `.br-wal-copy-*` staging
folder and its evidence intact. A nonzero exit, `failed.json`, or a missing
`complete.json` is not success. A process can die after directory publication
but before the completion receipt: never adopt that uncompleted candidate.
Retry the untouched source using another new destination after investigating.

Verify expected issue records before adopting the copy, especially recently
closed issues and their `closed_at` and `close_reason`. WAL checksums cannot
prove that a valid foreign WAL was originally paired with this main file.
Matching the independent reader proves equivalence to the supplied family's
classic SQLite state, not provenance or recovery of changes absent from it.
An operator can inspect the completed candidate without importing ambient JSONL:

```sh
br --db '/absolute/path/to/new-recovery-directory/beads.db' \
  --no-auto-import --no-auto-flush list --all --json
```

Keep the original and all evidence. Do not overwrite the original file, copy
old namespace/certificate sidecars over the new identity, or resume a shared
workspace against the new database until its br reads and a deliberate write
have been qualified. The tool does not switch a workspace automatically.

## Complete page-image verification and search/spatial schemas

On a serialization-capable Python/SQLite build, recovery now compares the
reconstructed file to SQLite's independent committed pager image of the
private **complete main/WAL pair**. SQLite, not the replay algorithm, decides
which WAL commit its reader sees. The page count, page size, exact byte length
and SHA-256 must match. No counters, reserved bytes, freelist pages or other
header fields are normalized away. The private oracle's main/WAL hashes must
also stay unchanged, and the candidate hash is rechecked before publication.

The receipt includes `page_image` with schema
`br.orphaned_wal.page_image.v1`, `database_pages`, `page_size`, `bytes` and
`sha256`. This is additional evidence, not a replacement for integrity and
typed-row checks. An unavailable serialization API retains the original
ordinary-table verification contract and emits no `page_image`. Once the API
is available, a serialization error or mismatch is a refusal, never a fallback.

This stronger witness permits previously refused database schemas:

- FTS5 tables, including internal, external-content and contentless variants;
- RTree and integer-RTree spatial indexes;
- ordinary tables that declare all three `rowid`, `_rowid_` and `oid` aliases.

Their exact database pages must match. FTS/RTree shadow tables still receive
typed-row witnesses. The verifier does not select virtual hidden columns
whose values may be process-local cursor handles. The logical witness records
these schema classes under `page_verified_tables` and binds their full image.
Other virtual modules remain refused; no extension is loaded to admit them.
Unknown declaration forms fail conservatively rather than guessing a module.

These schemas require **Python 3.11+ and a SQLite build exposing serialization**;
there is no row-only fallback for them. The same proof applies to strict copy,
explicit last-commit copies, missing-index restoration and resume. Existing
ordinary-table resume evidence stays compatible because its logical witness
format is unchanged. Serialization temporarily allocates a complete image,
and SQLite/Python may hold multiple copies of it. Its size is checked against
`--max-bytes` before allocation; choose that bound to fit available memory.

Page equality proves fidelity to the supplied family's SQLite-readable state.
It does not establish WAL provenance, restore commits beyond a damaged tail,
repair preexisting search-index inconsistency, or qualify FrankenSQLite's own
subsequent writes. Source exclusion, no-clobber publication, explicit source
SHM consent and all #556 guards remain unchanged. This is not automatic
in-place checkpointing inside `br`.

```sh
python3 tests/e2e_scripts/test_wal_page_image.py
python3 tests/e2e_scripts/test_wal_page_image.py \
  --recovery-binary '/absolute/path/to/installed/br-wal-recover'
```

The 21 helper tests passed on Linux with Python 3.13.5 and SQLite 3.46.1,
alongside all 21 existing resume tests. They use real abandoned WAL families,
verify recovered FTS searches and spatial queries, exercise UTF-16 and
512/65536-byte pages, preserve search data through restoration/resume and a
later write, and reject unsupported modules or missing serialization. On the
exact pre-change source, three planted row-equivalent image alterations were
accepted and the FTS5 fixture was refused; the new code rejects those altered
images and recovers that fixture. These controls do not claim observed
production corruption. The installed-executable mode is separate, has no
interpreter fallback, and was not run locally. Run it against the installed
companion; native `br`, full-suite and power-loss qualification remain outstanding.

## Restore only a missing index at the original path

The explicit `--restore-shm` mode keeps the original database inode and every
existing family file, and adds only its absent `-shm`. It does not checkpoint,
truncate, replace or rewrite WAL, main, certificates, or namespace records.
The complete verified recovery copy and source evidence are still produced.
Default copy-only behavior is unchanged.

```sh
python3 scripts/recover_orphaned_wal.py \
  --db '/absolute/path/to/selected.db' \
  --output '/absolute/path/to/new-recovery-evidence' \
  --restore-shm
```

Rehearse on a disposable copy first, and stop ALL br and external SQLite
users before operating on the original. This mode requires 64-bit Linux,
owner-controlled source files, and a trusted parent directory. The main file
and any engine namespace sidecars must belong to the effective user and must
not be group/other-writable. Shared/group-owned repair is not supported.
An existing SHM, even empty or short, is refused. **Do not delete an index to
make the database eligible.** An incomplete namespace gate/use pair is also
refused; the tool never creates or rebinds engine namespace records.

In addition to the main-file and br authority locks, restoration retains
exclusive locks in both Linux lock families on existing namespace gate/use
sidecars. This excludes idle engine bindings that need not be running SQL.
The exact locked descriptors are reused for capture and attestation. A file
appearing or changing identity cannot silently replace a guarded component.
All exclusions remain held through the final installation and completion
receipt. Lock contention is a refusal, not permission to proceed unguarded.

The SHM template is generated by stock SQLite only on a private main-plus-WAL
copy. Before installation the tool independently validates both native-endian
headers, checksums, salts, final commit, database size, reader/checkpoint fields,
and every page-array and hash-table entry against every validated WAL frame.
The complete segmented index is checked, not just its first header. Main/WAL
hashes must remain unchanged during the private engine read.

A second private rehearsal consumes the transferred index while its dead-man
switch and write/checkpoint/recovery lock ranges prevent SQLite from resetting
or repairing it. The full logical witness must match and the index bytes must
stay unchanged. The verified template is retained as `verified-shm`; its hash,
size and segment count appear under `verified_index` in the receipt. SHM is
native-endian derived state, so this template must never be reused on another
machine or after the original WAL changes.

The evidence directory is durably published before any source-family change.
A complete, synchronized index is then staged beside the source and installed
using atomic `RENAME_NOREPLACE`. A competing SHM is never overwritten. Existing
file contents, identities, permissions, modification/change timestamps and
presence are re-attested; ordinary access-time changes from reading are not
part of that witness. Additional installation evidence is retained:

- `shm-install-prepared.json` names the source, verified template and staging.
- `shm-install-complete.json` records the verified index installation.
- `complete.json` records completion of the whole requested operation.

On success, `database_path` names the original database, `recovered_copy_path`
names the standalone copy, `existing_source_files_unchanged` is true, and
`source_unchanged` is false because SHM was added. `checkpoint_performed` is
false. Leave the original WAL in place; it still contains committed data.

On any error or interruption, preserve both `.br-wal-copy-*` and `.br-wal-shm-*`
staging and the published evidence. Failure after the atomic install can leave
a complete SHM in place without a completion marker. The tool deliberately
does not roll it back or replace it on retry: another process could have
mapped it after the failed process exited. Missing completion is not success;
inspect the retained evidence before resuming users. Process-crash and injected
I/O-failure tests do not establish power-loss durability on every filesystem.

This is an operator-script recovery path, **not native automatic recovery in
br**. It repairs only an absent classic WAL index. Existing engine namespace,
certificate, schema or data problems remain separate, and restoring an index
does not prove the WAL's provenance. The actual-br test below must pass for
the chosen binary before deployment; stock-SQLite success alone is not native
FrankenSQLite qualification. No #556 guard or startup behavior is relaxed.

## Inspect the selected database without recovering it

```sh
br --db '/absolute/path/to/selected.db' info --json
br --db '/absolute/path/to/selected.db' doctor --json
```

The engine block includes `wal_recovery` when a regular WAL is longer than its
32-byte header and the on-disk SHM is absent or shorter than its two headers.
It reports `reason: missing_shm` or `short_shm`, the sampled WAL byte count,
`requires_quiescence: true`, and one of two kinds of advice.

Where br recovers the index itself (Linux, Android, macOS and iOS; #507), it
reports `code: WAL_INDEX_RECOVERY_AVAILABLE` and `recovery_argv`, which is
`br --db <selected database> doctor migrate-schema recover`. That command
rebuilds the index on a private copy of the complete family, verifies that it
exposes exactly the WAL's committed frames, and installs only that index; the
database and WAL keep every byte and nothing is checkpointed.
`automatic_recovery_supported` is `true` for `missing_shm`, because any writing
br command also rebuilds a missing index at startup, and `false` for
`short_shm`, which only the explicit command rebuilds. The `checkpoint_*` and
`integrity_check_*` fields are `null`.

On other hosts where the engine reads an on-disk index, br cannot recover it,
and the advice is the stock-SQLite workaround below: `code:
WAL_CHECKPOINT_REQUIRED`, `automatic_recovery_supported: false`,
`checkpoint_success_row: 0|0|0` and `integrity_check_success_row: ok`, with
`recovery_argv` `null`.

Every argv targets the selected database, not ambient `BEADS_DIR` or an assumed
`beads.db`. Human output also includes quoted POSIX-shell commands. The shell
dialect is labelled; argv is the portable representation. Non-UTF-8 paths do
not produce lossy executable commands.

This is metadata-only advice, not a WAL validator, lock acquisition, or repair
operation. It does not assert that the frames are complete, committed, or
uncheckpointed. Even one partial frame warrants preservation. A missing advice
block does not establish health: corrupt initialized indexes and unreadable or
non-regular sidecars require separate investigation. This diagnosis is disabled
where the engine does not use an on-disk WAL index.

## Operator-controlled checkpoint

The workaround in [GH #562](https://github.com/Dicklesworthstone/beads_rust/issues/562)
was verified with stock SQLite 3.46.1. br does not invoke it automatically.
Where doctor advises `WAL_INDEX_RECOVERY_AVAILABLE`, run `br doctor
migrate-schema recover` instead: it needs no checkpoint and keeps the WAL. This
workaround is for hosts where br cannot rebuild the index itself.

1. Stop **all** br processes and external SQLite users, including reader TUIs,
   and keep them stopped through preservation, checkpoint, and verification.
   A free `.br-db-openers-*` lease does not establish this condition: stock
   SQLite does not participate in that lease.
2. Preserve the complete stopped database family in a separate location. Keep
   the main file, WAL, any SHM and rollback journal, and the engine's certificate
   and namespace sidecars together. Do not delete sidecars, overwrite evidence,
   or copy only the main file as a purported backup of a WAL-bearing database.
3. Make another disposable family copy and rehearse there first. Point br at
   the copy to obtain commands for that copy. Verify expected records from an
   independent observation before and after; an old JSONL mirror is not proof.
4. Only after the rehearsal passes and the original remains quiescent, use the
   reported command for the original selected path. For a simple POSIX path:

   ```sh
   sqlite3 -batch -bail '/absolute/path/to/selected.db' 'PRAGMA wal_checkpoint(TRUNCATE);'
   ```

   Require the returned row to be **exactly `0|0|0`**. A zero process exit code
   is insufficient: a busy checkpoint can return a busy row without a shell
   error. A failed or partial checkpoint can have backfilled some pages; do
   not describe it as a byte-preserving refusal, delete its WAL, or claim
   recovery succeeded. Retain evidence and investigate contention or damage.
5. Run the reported read-only `PRAGMA integrity_check;` command and require
   `ok`. Also verify expected committed records, especially `status`,
   `closed_at`, and `close_reason`. A structurally valid database can still be
   missing a committed change; integrity alone cannot detect that loss.
   Confirm ordinary br reads and a deliberate write work before resuming other
   database users. Retain the pre-recovery family until verification is done.

The commands are advice sampled at diagnosis time, not identity-bound handles.
Do not execute them blindly after moving/replacing a database, changing its
path, or allowing another process to reopen it. Avoid normal br writes before
checkpoint verification; they remain guarded rather than silently repairing.

## Why the existing lease is not enough for automatic recovery

`src/sync/db_inode_lock.rs` deliberately places br's ordinary write-authority
byte outside SQLite's lock range. Its separate `RecoveryLock` instead takes
an OFD write lock over SQLite's main-file pending/reserved/shared range. That
excludes external SQLite users, including arriving connections, but it also
conflicts with a new SQLite connection opened by the recovery code itself.
`with_recovery_exclusion` consequently requires a filesystem-only callback.
Dropping that guard before opening an engine would create an exclusion gap.

A safe automatic checkpoint path still needs a qualified engine-level lock
handoff or checkpoint primitive, correct WAL/certificate handling, durable
crash behavior, and retained pre/post evidence. Passing WAL checksums or a
private-copy checkpoint is not sufficient authority to mutate a live family.
The explicit missing-index restoration above avoids a live engine open and
checkpoint entirely, as does br's own index recovery (#507); neither relaxes
any #556 payload guard.

See SQLite's [checkpoint API](https://sqlite.org/c3ref/wal_checkpoint_v2.html)
and [WAL format and locking](https://sqlite.org/walformat.html) for the engine
semantics underlying the quiescence and result checks.

## Regression qualification

```sh
python3 tests/e2e_scripts/test_recover_orphaned_wal.py
python3 tests/e2e_scripts/test_recover_orphaned_wal.py --br target/debug/br
python3 tests/e2e_scripts/wal_recovery_562.py --self-test
python3 tests/e2e_scripts/wal_recovery_562.py --br target/debug/br
```

The recovery suite executes the production script with real SQLite-generated
WALs: all 44 tests passed on 64-bit Linux, Python 3.13.5 and SQLite 3.46.1 in
three disjoint shards (15 + 15 + 14 tests, no skips). All original 28 cases
remain, covering copy recovery, two checksum byte orders, 512/65536-byte pages,
multiple commits and committed shrink, real locks, no-clobber races, rejected
lost-WAL candidates, retained evidence and process death during copy recovery.

The 16 additional tests exercise same-inode SHM restoration, complete segmented
index validation, protected-read rehearsal and planted invalid-index controls,
8,200 real commits crossing both first/subsequent segment boundaries, preserved
source bytes and later stock-SQLite writes. They cover existing/arriving peers
using flock and POSIX namespace locks, namespace inode exchange, refusal to
replace even a short SHM, competing index publication, post-install sync failure,
and process death immediately before and after the index rename. These are
process-crash and I/O-failure tests, not power-cut qualification.

The `--br` mode generates a tracker with an actual supplied binary and requires
both copy recovery and same-path SHM restoration to support br list/create/list
without losing the WAL-only closure or touching the ambient workspace. Its
first read of the restored source is by br, not a stock-SQLite source reader
that could mask an invalid template by repairing it. This mode is wired into
CI but was not run in the editing environment (no br, Cargo or RCH available).

The checkpoint harness's `--self-test` exercises real stock-SQLite commits and
checkpointing, busy result rejection, a main-only post-checkpoint observation,
full logical-data comparison, and the Linux OFD exclusion boundary. It **does
not test br**. Its `--br` mode uses the actual executable for missing-SHM
diagnostics, unchanged read/refusal families, absolute/relative `--db`, quoted
filenames, ambient workspace isolation, disposable rehearsal, and a
post-checkpoint br write. Neither harness accepts a user-supplied database;
observations and logs remain in new temporary directories. Existing #556
regressions remain intact. CI runs the script suite before the Rust build,
the actual-br modes after it, and retains all fixture/evidence directories.

Native Cargo checks, Clippy, formatting, inline Rust tests, and the actual-br
modes remain required for br qualification. Stock-SQLite-only results must
never be reported as a passing br build or proof of safe automatic recovery.
