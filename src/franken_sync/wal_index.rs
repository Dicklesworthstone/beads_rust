//! Narrow containment for the initialized, zero-page WAL index in GitHub #507.
//!
//! This is not a general SQLite repairer. The writable identity-bound recovery
//! open may quarantine this exact derived-cache signature, but only after
//! acquiring both the engine namespace and SQLite's main-file lock range.
//! Main/WAL/journal/certificate files are never rewritten or removed here.
//! The surrounding doctor recovery workflow still owns the complete backup,
//! private rehearsal, protected-byte comparison, and logical attestation.
//!
//! A read-only open only reports an advisory diagnosis. BusyRecovery by itself,
//! differing salts, and a missing/short index are NOT quarantine authority.
//! Neither is stock SQLite's checksummed empty index beside a header-only WAL:
//! the pinned engine admits it and binds its first write normally (GH #555).
//!
//! Database replacement also uses the same native exclusion primitive. Its
//! guard retains every main inode involved in an exchange and keeps namespace
//! admission closed without introducing a second durable recovery protocol.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

use fsqlite_vfs::FileIdentity;
use fsqlite_vfs::namespace::{NamespaceOpenIntent, PendingNamespaceOpen};
use sha2::{Digest, Sha256};

use super::FrankenError;

/// Owns a SQLite-compatible exclusive main-file range lock. Its platform
/// constructor lives in sync::db_inode_lock, the existing syscall boundary.
/// Closing this owned descriptor or handle releases its lock; unrelated closes
/// do not. Unix uses an OFD lock and Windows uses a mandatory byte-range lock.
#[derive(Debug)]
pub struct RecoveryLock {
    pub(crate) file: File,
}

/// Exclude engine and stock SQLite openers throughout a database replacement.
///
/// A br writer lock intentionally avoids SQLite's native byte range. It cannot
/// authorize replacing a main file that an external writer still owns. This
/// guard holds the cooperative opener lease, both namespace locks, and native
/// exclusion for every retained inode until the caller has published its
/// receipts or completed rollback. Engine inspection must use private copies.
///
/// Namespace admissions remain unbound: no live ledger is rewritten, and a
/// crash introduces no new durable intent beyond the caller's existing
/// recovery receipts. The engine's private-copy validator accepts completed
/// copied ledgers and torn bootstrap headers, while refusing unfinished or
/// unrecognized transition evidence. The live ledger stays unchanged.
#[derive(Debug)]
pub struct DatabaseReplacementExclusion {
    // Field order keeps native exclusion until every namespace and cooperative
    // opener hold has been released. No mutation happens during teardown.
    namespaces: Vec<(PathBuf, PendingNamespaceOpen)>,
    _exclusive_opener: crate::sync::DatabaseOpenerExclusiveHold,
    _opener_lease: crate::sync::DatabaseOpenerLease,
    inodes: Vec<(FileIdentity, RecoveryLock)>,
}

impl DatabaseReplacementExclusion {
    /// Acquire exclusion for the exact current main, without opening an engine.
    pub(crate) fn acquire(
        requested: &Path,
        expected_identity: FileIdentity,
    ) -> crate::Result<Self> {
        let path = replacement_path(requested)?;
        let mut lease = crate::sync::DatabaseOpenerLease::register(&path)?;
        let exclusive = lease
            .try_exclusive()
            .ok_or_else(replacement_opener_conflict)?;
        let mut guard = Self {
            namespaces: Vec::new(),
            _exclusive_opener: exclusive,
            _opener_lease: lease,
            inodes: Vec::new(),
        };
        guard.retain_candidate(&path, expected_identity)?;
        Ok(guard)
    }

    /// Retain a replacement or displaced inode before it can become live.
    ///
    /// Re-entering with a previously retained inode is harmless, including
    /// after an exchange moved it to a different name. Existing guards remain
    /// held if admission of an additional candidate fails.
    pub(crate) fn retain_candidate(
        &mut self,
        requested: &Path,
        expected_identity: FileIdentity,
    ) -> crate::Result<()> {
        let path = replacement_path(requested)?;
        // Replacement retains and exchanges main inodes rather than rewriting
        // their contents. Hard-link aliases remain on the displaced inode,
        // and the native lock below excludes SQLite access through every alias.
        // WAL recovery's single-link requirement still applies to its files.
        let file = open_regular_file(&path, true)?;
        if identity(&file)? != expected_identity {
            return Err(crate::BeadsError::SyncConflict {
                message: "Database replacement candidate no longer matches its retained identity"
                    .to_string(),
            });
        }
        require_replacement_payload_below_mandatory_lock(file.metadata()?.len())?;
        let native = if self.inodes.iter().any(|(id, _)| *id == expected_identity) {
            None
        } else {
            // Take the native lock before creating namespace sidecars. An
            // active stock SQLite connection must refuse before admission can
            // make this database look like a quiescent engine generation.
            Some(RecoveryLock::acquire(file).map_err(|error| match error {
                TryLockError::WouldBlock => replacement_opener_conflict(),
                TryLockError::Error(error) => crate::BeadsError::Io(error),
            })?)
        };
        let namespace = if self.namespaces.iter().any(|(name, _)| name == &path) {
            None
        } else {
            let pending = PendingNamespaceOpen::begin(&path, NamespaceOpenIntent::Shared).map_err(
                |error| match error {
                    FrankenError::Busy
                    | FrankenError::BusyRecovery
                    | FrankenError::IncompatiblePeerEngine { .. }
                    | FrankenError::DatabaseLocked { .. } => replacement_opener_conflict(),
                    other => crate::BeadsError::Database(other),
                },
            )?;
            if pending.expected_identity().is_some() {
                return Err(replacement_opener_conflict());
            }
            validate_replacement_namespace(&path, &pending)?;
            Some(pending)
        };
        // Identity is checked again after both admissions; neither a path race
        // nor a successful lock on a different inode authorizes a replacement.
        let named = open_regular_file(&path, false)?;
        if identity(&named)? != expected_identity {
            return Err(crate::BeadsError::SyncConflict {
                message: "Database replacement path changed while acquiring exclusion".to_string(),
            });
        }
        if let Some(native) = native {
            self.inodes.push((expected_identity, native));
        }
        if let Some(namespace) = namespace {
            self.namespaces.push((path, namespace));
        }
        Ok(())
    }

    /// Prove that a name still refers to one of this guard's locked inodes.
    pub(crate) fn verify_path(
        &self,
        requested: &Path,
        expected_identity: FileIdentity,
    ) -> crate::Result<()> {
        let retained = self
            .inodes
            .iter()
            .find(|(id, _)| *id == expected_identity)
            .ok_or_else(|| crate::BeadsError::SyncConflict {
                message: "Database replacement inode has no retained native exclusion".to_string(),
            })?;
        if identity(&retained.1.file)? != expected_identity
            || identity(&open_regular_file(&replacement_path(requested)?, false)?)?
                != expected_identity
        {
            return Err(crate::BeadsError::SyncConflict {
                message: "Database replacement name no longer identifies its locked generation"
                    .to_string(),
            });
        }
        Ok(())
    }
}

fn replacement_opener_conflict() -> crate::BeadsError {
    crate::BeadsError::SyncConflict {
        message: "Database replacement requires exclusive access; close other br and SQLite \
                  connections, preserve the database family, and retry"
            .to_string(),
    }
}

fn replacement_path(requested: &Path) -> io::Result<PathBuf> {
    let parent = requested
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(fs::canonicalize(parent)?.join(
        requested
            .file_name()
            .ok_or_else(|| invalid("missing database replacement filename"))?,
    ))
}

fn require_replacement_payload_below_mandatory_lock(length: u64) -> crate::Result<()> {
    // Windows range locks also deny reads through other descriptors. The raw
    // copy/hash protocol uses separate descriptors, so refuse before mutation
    // if payload overlaps SQLite's lock byte. Unix locks are advisory and do
    // not restrict large-database copying.
    if cfg!(windows) && length > 0x4000_0000 {
        return Err(crate::BeadsError::Config(
            "Database replacement on Windows requires the main file to be at most 1 GiB so \
             native SQLite exclusion cannot overlap the bytes being copied and verified; \
             preserve this larger database and migrate it on a supported Unix host"
                .to_string(),
        ));
    }
    Ok(())
}

#[cfg(any(unix, windows))]
fn validate_replacement_namespace(
    path: &Path,
    pending: &PendingNamespaceOpen,
) -> crate::Result<()> {
    if !pending.has_quiescent_record_bytes()? {
        return Ok(());
    }
    // Pending Shared owns the source gate/use locks exclusively, but does not
    // parse a quiescent ledger until bind. Validate a tiny owned copy using the
    // engine's parser; binding the live record would modify recovery evidence.
    let private = tempfile::Builder::new()
        .prefix("br-replacement-namespace-")
        .tempdir()?;
    let snapshot = private.path().join("snapshot.db");
    File::create_new(&snapshot)?;
    for suffix in ["-fsqlite-ns-gate", "-fsqlite-ns-use"] {
        let mut source = open_regular(&sidecar(path, suffix), false)?;
        let mut destination = File::create_new(sidecar(&snapshot, suffix))?;
        io::copy(&mut source, &mut destination)?;
    }
    crate::storage::sqlite::admit_private_snapshot_namespace(&private)
}

#[cfg(not(any(unix, windows)))]
fn validate_replacement_namespace(
    _path: &Path,
    _pending: &PendingNamespaceOpen,
) -> crate::Result<()> {
    Err(crate::BeadsError::Config(
        "Database replacement requires native namespace exclusion on this platform".to_string(),
    ))
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn open_regular_file(path: &Path, writable: bool) -> io::Result<File> {
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(invalid("WAL-index recovery refuses non-regular files"));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(writable);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(invalid(
            "WAL-index recovery descriptor is not a regular file",
        ));
    }
    Ok(file)
}

fn open_regular(path: &Path, writable: bool) -> io::Result<File> {
    let file = open_regular_file(path, writable)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata()?.nlink() != 1 {
            return Err(invalid("WAL-index recovery refuses hard-linked files"));
        }
    }
    Ok(file)
}

fn identity(file: &File) -> io::Result<FileIdentity> {
    FileIdentity::from_file(file)?
        .ok_or_else(|| invalid("WAL-index recovery cannot verify the file identity"))
}

/// Exclude both engine namespace admission and stock SQLite openers while a
/// verified derived WAL index is installed. The callback must stay filesystem-only.
pub fn with_recovery_exclusion<T>(
    requested: &Path,
    expected_identity: FileIdentity,
    operation: impl FnOnce() -> T,
) -> Result<T, FrankenError> {
    let parent = requested
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let path = fs::canonicalize(parent)?.join(
        requested
            .file_name()
            .ok_or_else(|| invalid("missing database filename"))?,
    );
    let main = open_regular(&path, true)?;
    if identity(&main)? != expected_identity {
        return Err(invalid("recovery database no longer matches the retained identity").into());
    }
    let pending = PendingNamespaceOpen::begin(&path, NamespaceOpenIntent::Shared)?;
    if pending.expected_identity().is_some() {
        return Err(FrankenError::BusyRecovery);
    }
    let locked = RecoveryLock::acquire(main).map_err(|error| match error {
        TryLockError::WouldBlock => FrankenError::BusyRecovery,
        TryLockError::Error(error) => error.into(),
    })?;
    verify_name(&path, &locked.file)?;
    let _namespace = if pending.has_quiescent_record_bytes()? {
        pending.bind_replacing_quiescent_record(expected_identity)?
    } else {
        pending.bind(expected_identity)?
    };
    let result = operation();
    verify_name(&path, &locked.file)?;
    Ok(result)
}

fn verify_name(path: &Path, retained: &File) -> io::Result<()> {
    if identity(&open_regular(path, false)?)? != identity(retained)? {
        return Err(invalid("WAL-index recovery path changed identity"));
    }
    Ok(())
}

fn prefix<const N: usize>(path: &Path) -> io::Result<Option<[u8; N]>> {
    let result: io::Result<[u8; N]> = (|| {
        let mut bytes = [0; N];
        open_regular(path, false)?.read_exact(&mut bytes)?;
        Ok(bytes)
    })();
    match result {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::UnexpectedEof
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("fixed-width WAL field"))
}

fn checksum(bytes: &[u8], mut state: [u32; 2], big_endian: bool) -> [u32; 2] {
    for pair in bytes.as_chunks::<8>().0 {
        let word = |bytes: &[u8]| {
            let bytes = bytes.try_into().expect("fixed-width checksum word");
            if big_endian {
                u32::from_be_bytes(bytes)
            } else {
                u32::from_le_bytes(bytes)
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

fn wal_layout(header: &[u8; 32]) -> io::Result<(u32, bool)> {
    let magic = be32(&header[..4]);
    let page_size = be32(&header[8..12]);
    if !matches!(magic, 0x377f_0682 | 0x377f_0683)
        || be32(&header[4..8]) != 3_007_000
        || !(512..=65_536).contains(&page_size)
        || !page_size.is_power_of_two()
    {
        return Err(invalid("invalid WAL header; refusing index quarantine"));
    }
    let big_endian = magic & 1 != 0;
    if checksum(&header[..24], [0, 0], big_endian) != [be32(&header[24..28]), be32(&header[28..32])]
    {
        return Err(invalid(
            "invalid WAL header checksum; refusing index quarantine",
        ));
    }
    Ok((page_size, big_endian))
}

fn poisoned_headers(wal: &[u8; 32], shm: &[u8; 96]) -> bool {
    // The WAL-index scalars are native endian; the salts are raw bytes copied
    // from the big-endian WAL header. Never compare native-decoded index salts
    // with big-endian-decoded WAL salts (a healthy little-endian index differs).
    let version = u32::from_ne_bytes(shm[..4].try_into().expect("version field"));
    wal_layout(wal).is_ok()
        && matches!(version, 0 | 3_007_000)
        && shm[..48] == shm[48..]
        && shm[12] == 1
        && shm[14..24].iter().all(|byte| *byte == 0)
        && shm[32..40].iter().all(|byte| *byte == 0)
}

/// Whether this target's storage engine admits the database through the
/// on-disk `-shm` WAL index.
///
/// On Unix frankensqlite memory-maps `-shm`, so its bytes decide admission and
/// #507's poison can latch `BusyRecovery`. On Windows the engine keeps the WAL
/// index in process-private memory rebuilt from the WAL on every open, and
/// uses `-shm` only as a lock sidecar: it never reads the file's bytes and
/// recreates a missing file on demand. There, neither a poison-shaped `-shm`
/// (stock SQLite writes exactly that shape beside a header-only WAL) nor a
/// missing one can affect admission, so nothing may be "recovered" (GH #520).
pub const ENGINE_READS_ON_DISK_WAL_INDEX: bool = cfg!(unix);

/// Whether this target can perform the identity-bound WAL-index quarantine:
/// these targets provide both the native byte-range guard and durable
/// quarantine primitive. Windows also provides native replacement exclusion,
/// but its engine does not read the on-disk WAL index, so quarantine remains
/// unsupported there.
pub const WAL_INDEX_QUARANTINE_SUPPORTED: bool = cfg!(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
));

/// Whether ordinary startup may enter automatic WAL-index recovery. Both the
/// engine must read the on-disk index *and* the quarantine must be possible;
/// on other Unix targets (FreeBSD, NetBSD, ...) entering recovery could only
/// fail as unsupported and wedge every command, so startup leaves the family
/// to the engine and `br doctor migrate-schema recover` reports the
/// limitation explicitly (GH #520 follow-up).
pub const STARTUP_WAL_INDEX_RECOVERY: bool =
    ENGINE_READS_ON_DISK_WAL_INDEX && WAL_INDEX_QUARANTINE_SUPPORTED;

fn probe(path: &Path) -> io::Result<bool> {
    probe_for_engine(path, ENGINE_READS_ON_DISK_WAL_INDEX)
}

fn probe_for_engine(path: &Path, engine_reads_on_disk_index: bool) -> io::Result<bool> {
    if !engine_reads_on_disk_index {
        return Ok(false);
    }
    let Some(wal) = prefix::<32>(&sidecar(path, "-wal"))? else {
        return Ok(false);
    };
    let Some(shm) = prefix::<96>(&sidecar(path, "-shm"))? else {
        return Ok(false);
    };
    // Stock readers legitimately leave this checksummed, unbound index when
    // the WAL has no frames. The pinned engine handles its first write now.
    // This probe is advisory; quarantine rechecks the exemption under locks
    // using the retained WAL descriptor before it can rename anything.
    Ok(poisoned_headers(&wal, &shm) && !stock_empty_probe(path, engine_reads_on_disk_index)?)
}

pub fn poisoned_index_present(path: &Path) -> io::Result<bool> {
    probe(path)
}

/// [`poisoned_index_present`] for an engine that does (or does not) read the
/// on-disk index, so both platform behaviors are testable on either host.
pub fn poisoned_index_present_for_engine(
    path: &Path,
    engine_reads_on_disk_index: bool,
) -> io::Result<bool> {
    probe_for_engine(path, engine_reads_on_disk_index)
}

/// Whether `shm` is stock SQLite's initialized, unindexed empty WAL index:
/// the header stock writes when it is the first connection to a family whose
/// WAL holds no frames (bv, the sqlite3 shell). It has #507's zero-page shape,
/// but a supported version, a valid native-order checksum, and no frame count.
fn unindexed_empty_headers(wal: &[u8; 32], shm: &[u8; 96]) -> bool {
    let native_big_endian = cfg!(target_endian = "big");
    let native = |bytes: &[u8]| u32::from_ne_bytes(bytes.try_into().expect("u32 field"));
    poisoned_headers(wal, shm)
        && native(&shm[..4]) == 3_007_000
        && shm[13] <= 1
        && checksum(&shm[..40], [0, 0], native_big_endian)
            == [native(&shm[40..44]), native(&shm[44..48])]
}

fn stock_empty_probe(path: &Path, engine_reads_on_disk_index: bool) -> io::Result<bool> {
    if !engine_reads_on_disk_index {
        return Ok(false);
    }
    let wal_path = sidecar(path, "-wal");
    // Only a bare header: any frame (or partial frame) makes the empty index
    // stale, and the engine then still requires recovery.
    match fs::symlink_metadata(&wal_path) {
        Ok(metadata) if metadata.file_type().is_file() && metadata.len() == 32 => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let Some(wal) = prefix::<32>(&wal_path)? else {
        return Ok(false);
    };
    let Some(shm) = prefix::<96>(&sidecar(path, "-shm"))? else {
        return Ok(false);
    };
    Ok(unindexed_empty_headers(&wal, &shm))
}

/// Whether the index beside `path` is stock SQLite's unindexed empty index
/// beside a header-only WAL: #507's shape as every stock reader of the
/// tracker (bv, the sqlite3 shell) leaves it. FrankenSQLite 0.4.6+ admits it
/// for reads (fsqlite GH#431). The pinned engine (0.4.10 and later) also
/// carries GH#443's first commit fix, so neither read-only snapshots nor
/// writable quarantine are needed for this valid state (br GH#555). Leave normal WAL locking and
/// generation binding to the engine, not an application-level SHM rewrite.
///
/// # Errors
/// Returns an error when a family member exists but cannot be read.
pub fn stock_empty_index_present(path: &Path) -> io::Result<bool> {
    stock_empty_probe(path, ENGINE_READS_ON_DISK_WAL_INDEX)
}

/// Whether a settled `-shm` index can never admit a reader of this WAL: it
/// was never initialized, or it describes another WAL generation or more
/// frames than the WAL holds. The engine answers every one of these with
/// "recovery required", which a read-only open cannot perform, so reads fail
/// with `BusyRecovery` until a writable open rebuilds the index in place.
///
/// This is the state any engine that kept its index in process memory leaves
/// behind: br 0.6.0 (fsqlite 0.3.x) never wrote the header, and when it runs
/// against a family a newer br already opened, it restarts the WAL without
/// updating the header the newer engine wrote (GH #521).
///
/// Only a quiescent header counts (both 48-byte copies identical); a torn or
/// half-written header stays the engine's to classify.
fn stale_headers(wal: &[u8; 32], shm: &[u8; 96], wal_frames: u64) -> bool {
    let Ok((page_size, big_endian)) = wal_layout(wal) else {
        return false;
    };
    if shm[..48] != shm[48..] {
        return false;
    }
    match shm[12] {
        0 => true,
        1 => {
            // szPage packs 65536 as 1; salts are raw big-endian WAL bytes.
            let size_field = u16::from_ne_bytes([shm[14], shm[15]]);
            let index_page_size = if size_field == 1 {
                65_536
            } else {
                u32::from(size_field)
            };
            let max_frame = u32::from_ne_bytes(shm[16..20].try_into().expect("mxFrame field"));
            index_page_size != page_size
                || shm[13] != u8::from(big_endian)
                || shm[32..40] != wal[16..24]
                || u64::from(max_frame) > wal_frames
        }
        _ => false,
    }
}

fn stale_probe_for_engine(path: &Path, engine_reads_on_disk_index: bool) -> io::Result<bool> {
    if !engine_reads_on_disk_index {
        return Ok(false);
    }
    let wal_path = sidecar(path, "-wal");
    let Some(wal) = prefix::<32>(&wal_path)? else {
        return Ok(false);
    };
    let Some(shm) = prefix::<96>(&sidecar(path, "-shm"))? else {
        return Ok(false);
    };
    let Ok((page_size, _)) = wal_layout(&wal) else {
        return Ok(false);
    };
    let wal_len = match fs::symlink_metadata(&wal_path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    // Do not round a partial first frame down to an empty WAL. Only exactly
    // 32 bytes can exempt the valid stock header from the stale-index path.
    if wal_len == 32 && unindexed_empty_headers(&wal, &shm) {
        return Ok(false);
    }
    let wal_frames = wal_len.saturating_sub(32) / (u64::from(page_size) + 24);
    Ok(stale_headers(&wal, &shm, wal_frames))
}

/// Whether the on-disk WAL index beside `path` is stale in a way only a
/// writable open can repair (see [`stale_headers`]). Always false where the
/// engine never reads the on-disk index (GH #520).
///
/// # Errors
/// Returns an error when a family member exists but cannot be read.
pub fn stale_index_present(path: &Path) -> io::Result<bool> {
    stale_probe_for_engine(path, ENGINE_READS_ON_DISK_WAL_INDEX)
}

/// [`stale_index_present`] for an engine that does (or does not) read the
/// on-disk index, so both platform behaviors are testable on either host.
///
/// # Errors
/// Returns an error when a family member exists but cannot be read.
pub fn stale_index_present_for_engine(
    path: &Path,
    engine_reads_on_disk_index: bool,
) -> io::Result<bool> {
    stale_probe_for_engine(path, engine_reads_on_disk_index)
}

pub(super) fn warn_if_poisoned(path: &str) {
    if probe(Path::new(path)).unwrap_or(false) {
        tracing::warn!(
            database = path,
            diagnostic = "WAL_INDEX_POISONED",
            "initialized zero-page WAL index observed beside a valid WAL header; \
             close database users, preserve the complete family, and run \
             `br doctor migrate-schema recover` on a supported native Unix host. \
             Do not rebuild from potentially stale JSONL or delete the WAL"
        );
    }
}

/// Return `true` when the on-disk `-shm` WAL index has a torn header (the two
/// 48-byte header copies disagree) beside a regular WAL sidecar.
///
/// FrankenSQLite 0.5.1 automatically runs first-attacher `-shm` recovery on
/// `SharedHeaderInvalid` even for unrecognized torn-header damage; ordinary
/// `br` opens must refuse with `BusyRecovery` so callers see the explicit
/// `br doctor migrate-schema recover` remediation instead of mutating live
/// sidecars implicitly.
pub(super) fn torn_wal_index_header_present(path: &str) -> bool {
    if !ENGINE_READS_ON_DISK_WAL_INDEX
        || path.is_empty()
        || path == ":memory:"
        || path.starts_with("file:")
    {
        return false;
    }
    let db = Path::new(path);
    let wal_path = sidecar(db, "-wal");
    let Ok(wal_meta) = fs::symlink_metadata(&wal_path) else {
        return false;
    };
    if !wal_meta.file_type().is_file() {
        return false;
    }
    let shm_path = sidecar(db, "-shm");
    let Ok(shm_meta) = fs::symlink_metadata(&shm_path) else {
        return false;
    };
    if !shm_meta.file_type().is_file() || shm_meta.len() < 96 {
        return false;
    }
    prefix::<96>(&shm_path)
        .ok()
        .flatten()
        .is_some_and(|shm| shm[..48] != shm[48..])
}

/// Refuse direct read-only engine opens when the on-disk `-shm` WAL index is
/// poisoned, stale, torn, or uninitialized beside a WAL sidecar.
///
/// FrankenSQLite 0.5.1 adopts stock SQLite's first-attacher recovery on plain
/// `SQLITE_OPEN_READ_ONLY` opens (`ReadOnlyWithWalIndexRecovery`), which would
/// silently rewrite `-shm` on disk when no peer is attached. Observational
/// read-only opens in `br` must never mutate the live database family; callers
/// that read behind a damaged index route through a private snapshot
/// (`SqliteStorage::open_current_read_only`), while recovery paths explicitly
/// rebuild under database-family write authority.
pub(super) fn read_only_open_must_refuse_wal_index(path: &str) -> bool {
    if !ENGINE_READS_ON_DISK_WAL_INDEX
        || path.is_empty()
        || path == ":memory:"
        || path.starts_with("file:")
    {
        return false;
    }
    let db = Path::new(path);
    if poisoned_index_present(db).unwrap_or(false)
        || stale_index_present(db).unwrap_or(false)
        || torn_wal_index_header_present(path)
    {
        return true;
    }
    let wal_path = sidecar(db, "-wal");
    let Ok(wal_meta) = fs::symlink_metadata(&wal_path) else {
        return false;
    };
    if !wal_meta.file_type().is_file() {
        return false;
    }
    let shm_path = sidecar(db, "-shm");
    let Ok(shm_meta) = fs::symlink_metadata(&shm_path) else {
        return false;
    };
    if !shm_meta.file_type().is_file() {
        return false;
    }
    if shm_meta.len() < 96 {
        return true;
    }
    wal_meta.len() == 0
        && prefix::<96>(&shm_path)
            .ok()
            .flatten()
            .is_some_and(|shm| shm[..48] == shm[48..] && shm[12] == 0)
}

/// The frames a SQLite reader may use from a WAL, found by SQLite's own
/// recovery rule: complete frames are read while their salts and the rolling
/// checksum hold, and the last commit frame among them ends what readers see.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommittedWalPrefix {
    page_size: u32,
    big_endian: bool,
    /// The WAL header's salts, as raw bytes.
    salts: [u8; 8],
    /// Frames through the last commit frame (0 when no frame committed).
    frames: u32,
    /// Database size in pages recorded by that commit frame.
    database_pages: u32,
    /// The rolling checksum stored in that commit frame.
    checksum: [u32; 2],
    /// The page number of each frame in `1..=frames`.
    pages: Vec<u32>,
}

/// Scan a WAL as SQLite's recovery does. An uncommitted, partial or
/// older-generation tail ends the scan and is dropped exactly as SQLite drops
/// it: none of it holds a commit a reader could have seen. Damage that the
/// rule would also drop, but that cannot be told apart from lost committed
/// data, refuses instead: a frame carrying this WAL's salts that fails its
/// checksum, and a frame carrying them after the scan ended (SQLite writes a
/// generation's frames contiguously from the start of the file).
fn scan_committed_wal(main: &mut File, wal: &mut File) -> io::Result<CommittedWalPrefix> {
    let mut database_header = [0; 100];
    main.rewind()?;
    main.read_exact(&mut database_header)?;
    if &database_header[..16] != b"SQLite format 3\0" {
        return Err(invalid("invalid main database header"));
    }
    let encoded = u16::from_be_bytes([database_header[16], database_header[17]]);
    let database_page_size = if encoded == 1 {
        65_536
    } else {
        u32::from(encoded)
    };
    let mut header = [0; 32];
    wal.rewind()?;
    wal.read_exact(&mut header)?;
    let (page_size, big_endian) = wal_layout(&header)?;
    if page_size != database_page_size {
        return Err(invalid("WAL and main database page sizes differ"));
    }
    let frame_size = u64::from(page_size) + 24;
    let complete_frames = wal.metadata()?.len().saturating_sub(32) / frame_size;
    let mut frame = vec![0; usize::try_from(frame_size).map_err(|_| invalid("WAL frame size"))?];
    let mut state = [be32(&header[24..28]), be32(&header[28..32])];
    let mut prefix = CommittedWalPrefix {
        page_size,
        big_endian,
        salts: header[16..24].try_into().expect("WAL salt bytes"),
        frames: 0,
        database_pages: 0,
        checksum: state,
        pages: Vec::new(),
    };
    let mut pending = Vec::new();
    let mut scanned = 0;
    while scanned < complete_frames {
        wal.read_exact(&mut frame)?;
        scanned += 1;
        if frame[8..16] != header[16..24] {
            // A frame of an older generation: SQLite's recovery stops here.
            while scanned < complete_frames {
                wal.read_exact(&mut frame)?;
                scanned += 1;
                if frame[8..16] == header[16..24] {
                    return Err(invalid(&format!(
                        "WAL frame {scanned} belongs to this WAL generation but follows a \
                         frame of another; refusing recovery that would drop it"
                    )));
                }
            }
            break;
        }
        state = checksum(&frame[..8], state, big_endian);
        state = checksum(&frame[24..], state, big_endian);
        if state != [be32(&frame[16..20]), be32(&frame[20..24])] {
            return Err(invalid(&format!(
                "WAL frame {scanned} carries this WAL's salts but fails its checksum; \
                 refusing recovery that would drop it"
            )));
        }
        let page = be32(&frame[..4]);
        if matches!(page, 0 | u32::MAX) {
            return Err(invalid(&format!(
                "WAL frame {scanned} names invalid page {page}"
            )));
        }
        pending.push(page);
        let database_pages = be32(&frame[4..8]);
        if database_pages != 0 {
            prefix.pages.append(&mut pending);
            prefix.frames = u32::try_from(prefix.pages.len())
                .map_err(|_| invalid("WAL frame count exceeds a WAL index"))?;
            prefix.database_pages = database_pages;
            prefix.checksum = state;
        }
    }
    Ok(prefix)
}

/// Validate the WAL before its poisoned index is set aside for the engine to
/// rebuild (see [`scan_committed_wal`] for what is dropped and what refuses).
fn validate_wal(main: &mut File, wal: &mut File) -> io::Result<()> {
    scan_committed_wal(main, wal).map(|_| ())
}

/// Bytes in one shared-memory WAL-index segment.
const WAL_INDEX_SEGMENT_BYTES: usize = 32 * 1024;
/// The WAL-index header (two copies) and checkpoint information.
const WAL_INDEX_HEADER_BYTES: usize = 136;
/// Frames indexed by the first segment, after its header.
const WAL_INDEX_FIRST_SEGMENT_FRAMES: u32 = 4062;
/// Frames indexed by every later segment.
const WAL_INDEX_SEGMENT_FRAMES: u32 = 4096;
/// Offset of each segment's hash table, after its page array.
const WAL_INDEX_HASH_OFFSET: usize = 16 * 1024;
const WAL_INDEX_HASH_SLOTS: u32 = 8192;
const WAL_INDEX_READ_MARK_UNUSED: u32 = u32::MAX;

/// Verify, after a private recovery rebuilt the WAL index beside `path`, that
/// the index exposes exactly the committed frames SQLite's recovery rule finds
/// in the WAL, independently of the engine that wrote it. A checksummed header
/// is not enough: the header must bind this WAL (page size, checksum order,
/// salts, last commit, its page count and checksum), claim no checkpointed
/// frames (the main file is unchanged), and every committed frame must be in
/// the page array and reachable through its hash chain, so readers find every
/// committed page. The layout is SQLite's (native-endian scalars; salts are
/// the WAL's raw bytes), which the engine shares with stock SQLite readers.
///
/// Returns the SHA-256 (lowercase hex) of the index bytes it verified, so a
/// caller can bind them to the bytes it installs.
///
/// # Errors
/// Returns an error when the family cannot be read, the WAL fails
/// [`scan_committed_wal`], or the index differs from the WAL in any of the
/// ways above.
pub fn verify_recovered_index(path: &Path) -> io::Result<String> {
    let mut main = open_regular(path, false)?;
    let mut wal = open_regular(&sidecar(path, "-wal"), false)?;
    let mut shm = open_regular(&sidecar(path, "-shm"), false)?;
    let prefix = scan_committed_wal(&mut main, &mut wal)?;
    let mut index = Vec::new();
    shm.read_to_end(&mut index)?;
    if index.len() < WAL_INDEX_HEADER_BYTES {
        return Err(invalid("recovered WAL index is shorter than its header"));
    }
    verify_index_header(&index, &prefix)?;
    verify_index_frames(&index, &prefix)?;
    Ok(crate::util::hex_encode(&Sha256::digest(&index)))
}

/// A native-endian WAL-index scalar.
fn index_u32(index: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(index[offset..offset + 4].try_into().expect("u32 field"))
}

/// The header and checkpoint information of [`verify_recovered_index`].
fn verify_index_header(index: &[u8], prefix: &CommittedWalPrefix) -> io::Result<()> {
    let native = |offset: usize| index_u32(index, offset);
    if index[..48] != index[48..96] || native(0) != 3_007_000 || index[12] != 1 {
        return Err(invalid(
            "recovered WAL index header is uninitialized or its two copies disagree",
        ));
    }
    if checksum(&index[..40], [0, 0], cfg!(target_endian = "big")) != [native(40), native(44)] {
        return Err(invalid("recovered WAL index header checksum mismatch"));
    }
    let encoded_page_size = if prefix.page_size == 65_536 {
        1
    } else {
        u16::try_from(prefix.page_size).map_err(|_| invalid("WAL page size"))?
    };
    if index[13] != u8::from(prefix.big_endian)
        || u16::from_ne_bytes([index[14], index[15]]) != encoded_page_size
        || index[32..40] != prefix.salts
    {
        return Err(invalid(
            "recovered WAL index does not describe this WAL's page size, checksum order and salts",
        ));
    }
    if native(16) != prefix.frames {
        return Err(invalid(&format!(
            "recovered WAL index exposes {} frames, but the WAL's committed prefix has {}",
            native(16),
            prefix.frames
        )));
    }
    if prefix.frames > 0
        && (native(20) != prefix.database_pages || [native(24), native(28)] != prefix.checksum)
    {
        return Err(invalid(
            "recovered WAL index does not end at the WAL's last commit",
        ));
    }
    // A reader may skip frames the index says were copied into the main file.
    if native(96) != 0 {
        return Err(invalid(
            "recovered WAL index claims checkpointed frames, but the main file is unchanged",
        ));
    }
    for slot in 0..5 {
        let mark = native(100 + 4 * slot);
        if mark != WAL_INDEX_READ_MARK_UNUSED && mark > prefix.frames {
            return Err(invalid(&format!(
                "recovered WAL index read mark {slot} ({mark}) is past the committed prefix"
            )));
        }
    }
    Ok(())
}

/// The page array and hash chains of [`verify_recovered_index`]: every
/// committed frame is mapped to its page and reachable from its hash slot.
fn verify_index_frames(index: &[u8], prefix: &CommittedWalPrefix) -> io::Result<()> {
    for (frame, &page) in (1..=prefix.frames).zip(&prefix.pages) {
        let (segment, local) = if frame <= WAL_INDEX_FIRST_SEGMENT_FRAMES {
            (0, frame)
        } else {
            let later = frame - WAL_INDEX_FIRST_SEGMENT_FRAMES - 1;
            (
                1 + later / WAL_INDEX_SEGMENT_FRAMES,
                later % WAL_INDEX_SEGMENT_FRAMES + 1,
            )
        };
        let base = usize::try_from(segment).map_err(|_| invalid("WAL index segment"))?
            * WAL_INDEX_SEGMENT_BYTES;
        if index.len() < base + WAL_INDEX_SEGMENT_BYTES {
            return Err(invalid(&format!(
                "recovered WAL index has no segment for frame {frame}"
            )));
        }
        let array = base
            + if segment == 0 {
                WAL_INDEX_HEADER_BYTES
            } else {
                0
            };
        let local_index = usize::try_from(local).map_err(|_| invalid("WAL index entry"))?;
        let mapped = index_u32(index, array + 4 * (local_index - 1));
        if mapped != page {
            return Err(invalid(&format!(
                "recovered WAL index maps frame {frame} to page {mapped}, but the frame holds page {page}"
            )));
        }
        let hash = base + WAL_INDEX_HASH_OFFSET;
        let mut slot = page.wrapping_mul(383) & (WAL_INDEX_HASH_SLOTS - 1);
        let mut reachable = false;
        for _ in 0..WAL_INDEX_HASH_SLOTS {
            let at = hash + 2 * usize::try_from(slot).map_err(|_| invalid("hash slot"))?;
            let value = u16::from_ne_bytes([index[at], index[at + 1]]);
            if value == 0 {
                break;
            }
            if u32::from(value) == local {
                reachable = true;
                break;
            }
            slot = (slot + 1) & (WAL_INDEX_HASH_SLOTS - 1);
        }
        if !reachable {
            return Err(invalid(&format!(
                "recovered WAL index cannot reach frame {frame} (page {page}) through its hash table"
            )));
        }
    }
    Ok(())
}

fn hash_file(file: &mut File) -> io::Result<String> {
    file.rewind()?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 16 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            return Ok(crate::util::hex_encode(&hash.finalize()));
        }
        hash.update(&buffer[..count]);
    }
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "directory synchronization unavailable",
        ))
    }
}

fn quarantine_name(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        // No unlink fallback: a filesystem without atomic no-replace support
        // must retain the live cache instead of risking an evidence overwrite.
        renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    {
        let _ = (from, to);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic WAL-index quarantine unavailable",
        ))
    }
}

/// Only the identity-bound writable recovery open calls this function. It
/// returns false for every signature outside #507, preserving BusyRecovery's
/// ordinary contention meaning. Failure after quarantine leaves a missing
/// regenerable cache and retained evidence, never reinstalls poisoned state.
#[allow(clippy::too_many_lines)]
pub(super) fn quarantine_poisoned_index(
    path: &str,
    expected_identity: FileIdentity,
) -> Result<bool, FrankenError> {
    let requested = Path::new(path);
    if !probe(requested)? {
        return Ok(false);
    }
    let parent = requested
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent)?;
    let path = parent.join(
        requested
            .file_name()
            .ok_or_else(|| invalid("missing database filename"))?,
    );
    let main = open_regular(&path, true)?;
    if identity(&main)? != expected_identity {
        return Err(invalid("recovery database no longer matches the retained identity").into());
    }
    // Shared admission obtains both locks exclusively for a quiescent
    // namespace; expected_identity=Some means we joined a live peer instead.
    let pending = PendingNamespaceOpen::begin(&path, NamespaceOpenIntent::Shared)?;
    if pending.expected_identity().is_some() {
        return Err(FrankenError::BusyRecovery);
    }
    let mut locked = RecoveryLock::acquire(main).map_err(|error| match error {
        TryLockError::WouldBlock => FrankenError::BusyRecovery,
        TryLockError::Error(error) => error.into(),
    })?;
    verify_name(&path, &locked.file)?;
    let _namespace = if pending.has_quiescent_record_bytes()? {
        pending.bind_replacing_quiescent_record(expected_identity)?
    } else {
        pending.bind(expected_identity)?
    };
    let wal_path = sidecar(&path, "-wal");
    let shm_path = sidecar(&path, "-shm");
    let mut wal = open_regular(&wal_path, false)?;
    let mut shm = open_regular(&shm_path, true)?;
    let mut wal_header = [0; 32];
    let mut shm_headers = [0; 96];
    wal.read_exact(&mut wal_header)?;
    shm.read_exact(&mut shm_headers)?;
    // Recheck using the locked family's retained descriptors: a stock reader
    // may have initialized a valid empty index since the advisory probe.
    if !poisoned_headers(&wal_header, &shm_headers)
        || (wal.metadata()?.len() == 32 && unindexed_empty_headers(&wal_header, &shm_headers))
    {
        return Ok(false);
    }
    validate_wal(&mut locked.file, &mut wal)?;
    let main_hash = hash_file(&mut locked.file)?;
    let wal_hash = hash_file(&mut wal)?;
    let shm_hash = hash_file(&mut shm)?;
    // Preparation owns no unique forensic state yet: an ordinary error must
    // not accumulate .br-wal-index-* directories on each retry (GH #523).
    let scratch = tempfile::Builder::new()
        .prefix(".br-wal-index-")
        .tempdir_in(&parent)?;
    let retained = scratch.path().to_path_buf();
    let mut temporary = Some(scratch);
    let destination = retained.join("poisoned-shm");
    let operation = (|| -> io::Result<()> {
        #[cfg(test)]
        tests::fail_at_recovery_boundary("allocated")?;
        let receipt = serde_json::json!({
            "schema_version": "br.wal_index.quarantine.v1",
            "database_path": path.display().to_string(),
            "reason": "initialized-zero-page-wal-index",
            "main_sha256": &main_hash,
            "wal_sha256": &wal_hash,
            "shm_sha256": &shm_hash,
            "retained_index": destination.display().to_string(),
            // Announces that a finished quarantine writes this marker, so
            // retention never mistakes an unmarked one for a legacy success.
            "completion_marker": QUARANTINE_COMPLETE,
        });
        let mut marker = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(retained.join(QUARANTINE_PREPARED))?;
        marker.write_all(
            serde_json::to_string_pretty(&receipt)
                .map_err(io::Error::other)?
                .as_bytes(),
        )?;
        marker.sync_all()?;
        shm.sync_all()?;
        sync_directory(&retained)?;
        sync_directory(&parent)?;
        #[cfg(test)]
        tests::fail_at_recovery_boundary("prepared")?;
        #[cfg(test)]
        tests::crash_at_recovery_boundary("prepared");
        verify_name(&path, &locked.file)?;
        verify_name(&wal_path, &wal)?;
        verify_name(&shm_path, &shm)?;
        // Even inside this call's private directory, never clobber an entry.
        let renamed = quarantine_name(&shm_path, &destination);
        #[cfg(test)]
        let renamed = renamed.and_then(|()| tests::fail_at_recovery_boundary("rename-result"));
        // From the first possible transfer of evidence onward, retention is
        // unconditional, even when rename reports an indeterminate failure.
        // Only a definitely absent destination permits temporary cleanup.
        if renamed.is_ok()
            || !matches!(
                fs::symlink_metadata(&destination),
                Err(error) if error.kind() == io::ErrorKind::NotFound
            )
        {
            let _ = temporary
                .take()
                .expect("quarantine preparation is owned")
                .keep();
        }
        renamed?;
        #[cfg(test)]
        tests::fail_at_recovery_boundary("renamed")?;
        #[cfg(test)]
        tests::crash_at_recovery_boundary("renamed");
        sync_directory(&retained)?;
        sync_directory(&parent)?;
        verify_name(&destination, &shm)?;
        if hash_file(&mut locked.file)? != main_hash
            || hash_file(&mut wal)? != wal_hash
            || hash_file(&mut shm)? != shm_hash
        {
            return Err(invalid(
                "recovery payload changed; inspect retained evidence before retrying",
            ));
        }
        #[cfg(test)]
        tests::fail_at_recovery_boundary("durable")?;
        #[cfg(test)]
        tests::crash_at_recovery_boundary("durable");
        Ok(())
    })();
    if let Err(error) = operation {
        let disposition = if let Some(scratch) = temporary {
            match scratch.close() {
                Ok(()) => "no index quarantined; temporary preparation removed".to_string(),
                Err(cleanup) => format!(
                    "no index quarantined; temporary preparation cleanup failed at {}: {cleanup}",
                    retained.display()
                ),
            }
        } else {
            format!("evidence retained at {}", retained.display())
        };
        return Err(FrankenError::internal(format!(
            "WAL-index quarantine did not complete: {error}; {disposition}"
        )));
    }
    // Retention marker only: without it the directory is simply kept, so a
    // failure to write it must not turn a verified quarantine into an error.
    if let Err(error) = write_quarantine_complete(&retained, &destination) {
        tracing::warn!(
            retained = %retained.display(),
            %error,
            "could not mark the quarantined WAL index complete; evidence is retained for later verification"
        );
    }
    tracing::warn!(
        database = %path.display(),
        retained = %retained.display(),
        "quarantined poisoned WAL index; main database and WAL preserved byte-for-byte"
    );
    Ok(true)
}

/// Prefix of the directory each quarantine retains beside the database.
const QUARANTINE_PREFIX: &str = ".br-wal-index-";
/// A quarantine directory renamed aside for removal; revalidated on restart.
const QUARANTINE_PRUNING_PREFIX: &str = ".br-pruning-wal-index-";
/// Written once a quarantine completed and its payload was verified.
const QUARANTINE_COMPLETE: &str = "quarantine-complete.json";
const QUARANTINE_PREPARED: &str = "prepared.json";
const QUARANTINED_INDEX: &str = "poisoned-shm";

fn write_quarantine_complete(retained: &Path, destination: &Path) -> io::Result<()> {
    let receipt = serde_json::json!({
        "schema_version": "br.wal_index.quarantine.v1",
        "stage": "complete",
        "retained_index": destination.display().to_string(),
    });
    let mut marker = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(retained.join(QUARANTINE_COMPLETE))?;
    marker.write_all(
        serde_json::to_string_pretty(&receipt)
            .map_err(io::Error::other)?
            .as_bytes(),
    )?;
    marker.sync_all()?;
    sync_directory(retained)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct QuarantinePreparation {
    schema_version: String,
    database_path: String,
    reason: String,
    main_sha256: String,
    wal_sha256: String,
    shm_sha256: String,
    retained_index: String,
    // Missing means the known legacy format. An explicit null is unproven,
    // just like an unknown marker name, and must not enter that exception.
    #[serde(default, deserialize_with = "deserialize_completion_marker")]
    completion_marker: Option<String>,
}

fn deserialize_completion_marker<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    <String as serde::Deserialize>::deserialize(deserializer).map(Some)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct QuarantineCompletion {
    schema_version: String,
    stage: String,
    retained_index: String,
}

/// Read only recognized regular receipt files. Partial, unknown, duplicate,
/// missing, and aliased evidence never supplies authority to remove a run.
fn read_quarantine_receipt<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let mut file = match open_regular(path, false) {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let receipt = match serde_json::from_reader(&mut file) {
        Ok(receipt) => receipt,
        Err(error) if error.is_io() => return Err(io::Error::other(error)),
        Err(_) => return Ok(None),
    };
    verify_name(path, &file)?;
    Ok(Some(receipt))
}

/// Classify a `.br-wal-index-*` directory: `None` unless its receipt names
/// the database at `database_path` (another database's, or an unreadable
/// receipt, is neither counted nor removed); otherwise whether it is a
/// finished quarantine that may be removed once old enough.
///
/// Both current and legacy runs must hold exactly their recognized regular
/// receipts and the unchanged retained index, and no recovery failure receipt
/// may name the directory. Current runs also need a valid completion receipt
/// agreeing with the preparation; mere file creation is not completion.
/// `recorded_dir` preserves the original name after a verified run was renamed
/// aside for pruning. Partially removed runs that lost their proof are kept.
fn quarantine_status(
    dir: &Path,
    recorded_dir: &Path,
    database_path: &str,
    failure_receipts: &[String],
) -> io::Result<Option<bool>> {
    let Some(receipt) =
        read_quarantine_receipt::<QuarantinePreparation>(&dir.join(QUARANTINE_PREPARED))?
    else {
        return Ok(None);
    };
    if receipt.database_path != database_path {
        return Ok(None);
    }
    Ok(Some(quarantine_is_finished(
        dir,
        recorded_dir,
        &receipt,
        failure_receipts,
    )?))
}

/// Whether `dir` (recorded at `recorded_dir`) is a finished quarantine of the
/// database at `database_path`, by the same evidence rules as
/// [`prune_quarantined_indexes`]. A recovery rehearsal leaves one inside its
/// private `recovery-probe/` copy when the probe's index was poisoned
/// (GH#545); recovery-run retention needs to recognize it there.
///
/// # Errors
/// Returns an error when the directory or its receipts cannot be read.
pub fn is_finished_quarantine(
    dir: &Path,
    recorded_dir: &Path,
    database_path: &str,
) -> io::Result<bool> {
    let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
        return Ok(false);
    };
    if !name.starts_with(QUARANTINE_PREFIX) {
        return Ok(false);
    }
    Ok(quarantine_status(dir, recorded_dir, database_path, &[])? == Some(true))
}

fn quarantine_is_finished(
    dir: &Path,
    recorded_dir: &Path,
    receipt: &QuarantinePreparation,
    failure_receipts: &[String],
) -> io::Result<bool> {
    let Some(recorded_name) = recorded_dir.file_name().and_then(|name| name.to_str()) else {
        return Ok(false);
    };
    let Some(current_name) = dir.file_name().and_then(|name| name.to_str()) else {
        return Ok(false);
    };
    if failure_receipts
        .iter()
        .any(|failure| failure.contains(recorded_name) || failure.contains(current_name))
    {
        return Ok(false);
    }
    let valid_hash = |value: &str| {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    if receipt.schema_version != "br.wal_index.quarantine.v1"
        || receipt.reason != "initialized-zero-page-wal-index"
        || receipt.retained_index != recorded_dir.join(QUARANTINED_INDEX).display().to_string()
        || !valid_hash(&receipt.main_sha256)
        || !valid_hash(&receipt.wal_sha256)
        || !valid_hash(&receipt.shm_sha256)
    {
        return Ok(false);
    }
    let marked = match receipt.completion_marker.as_deref() {
        None => false,
        Some(QUARANTINE_COMPLETE) => true,
        Some(_) => return Ok(false),
    };
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            return Ok(false);
        }
        names.push(entry.file_name());
    }
    names.sort();
    // Sorted: "poisoned-shm" < "prepared.json" < "quarantine-complete.json".
    let expected_names = if marked {
        vec![QUARANTINED_INDEX, QUARANTINE_PREPARED, QUARANTINE_COMPLETE]
    } else {
        vec![QUARANTINED_INDEX, QUARANTINE_PREPARED]
    };
    if names != expected_names {
        return Ok(false);
    }
    if marked {
        let Some(completion) =
            read_quarantine_receipt::<QuarantineCompletion>(&dir.join(QUARANTINE_COMPLETE))?
        else {
            return Ok(false);
        };
        if completion.schema_version != receipt.schema_version
            || completion.stage != "complete"
            || completion.retained_index != receipt.retained_index
        {
            return Ok(false);
        }
    }
    let index = dir.join(QUARANTINED_INDEX);
    let mut retained = match open_regular(&index, false) {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    if hash_file(&mut retained)? != receipt.shm_sha256 {
        return Ok(false);
    }
    verify_name(&index, &retained)?;
    Ok(true)
}

fn open_quarantine_directory(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS);
    }
    let directory = options.open(path)?;
    if !directory.metadata()?.is_dir() || !fs::symlink_metadata(path)?.file_type().is_dir() {
        return Err(invalid(
            "WAL-index pruning refuses a non-directory or alias",
        ));
    }
    // Retain the descriptor until the final comparison and deletion. File IDs
    // can be reused after their objects are released.
    let _ = identity(&directory)?;
    Ok(directory)
}

/// Recheck the staged generation immediately before removal. This rejects
/// observed replacement or evidence drift since discovery; it does not make
/// recursive deletion atomic against arbitrary concurrent filesystem writers.
fn remove_verified_quarantine(
    dir: &Path,
    recorded_dir: &Path,
    database_path: &str,
    failure_receipts: &[String],
    retained_directory: &File,
) -> io::Result<bool> {
    let expected_identity = identity(retained_directory)?;
    if identity(&open_quarantine_directory(dir)?)? != expected_identity
        || quarantine_status(dir, recorded_dir, database_path, failure_receipts)? != Some(true)
        || identity(&open_quarantine_directory(dir)?)? != expected_identity
    {
        return Ok(false);
    }
    sync_directory(
        dir.parent()
            .ok_or_else(|| invalid("quarantine directory has no parent"))?,
    )?;
    fs::remove_dir_all(dir)?;
    Ok(true)
}

/// Remove this database's finished WAL-index quarantine directories
/// (`.br-wal-index-*` beside it) that are both outside the newest `keep` and
/// older than `min_age`, by the time their receipt was written. Failed,
/// partial and foreign directories are never removed (see
/// [`quarantine_status`]); `failure_receipts` holds the text of every
/// recovery failure receipt, which names the directory a failed quarantine
/// retained. Returns the removed directories.
///
/// # Errors
/// Returns an error when the database directory cannot be read.
#[allow(clippy::too_many_lines)]
pub fn prune_quarantined_indexes(
    db_path: &Path,
    keep: usize,
    min_age: std::time::Duration,
    now: std::time::SystemTime,
    failure_receipts: &[String],
) -> io::Result<Vec<PathBuf>> {
    // Staging must preserve any existing destination. Where that primitive is
    // unavailable, retain all evidence, including interrupted staging names.
    if !WAL_INDEX_QUARANTINE_SUPPORTED {
        return Ok(Vec::new());
    }
    let parent = db_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent)?;
    let database_path = parent
        .join(
            db_path
                .file_name()
                .ok_or_else(|| invalid("missing database filename"))?,
        )
        .display()
        .to_string();
    let remove =
        |dir: &Path, recorded_dir: &Path, directory: &File| match remove_verified_quarantine(
            dir,
            recorded_dir,
            &database_path,
            failure_receipts,
            directory,
        ) {
            Ok(true) => {}
            Ok(false) => tracing::warn!(
                dir = %dir.display(),
                "WAL-index pruning evidence changed; staged directory is retained"
            ),
            Err(error) => tracing::warn!(
                dir = %dir.display(), %error, "could not remove old WAL-index quarantine"
            ),
        };
    let mut quarantines = Vec::new();
    for entry in fs::read_dir(&parent)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(original_suffix) = name.strip_prefix(QUARANTINE_PRUNING_PREFIX) {
            if original_suffix.is_empty() {
                continue;
            }
            let original = parent.join(format!("{QUARANTINE_PREFIX}{original_suffix}"));
            let directory = open_quarantine_directory(&entry.path())?;
            // The prefix alone is never deletion authority. Recheck intact
            // evidence against its original path and this database; a partial
            // removal that erased that proof must remain for diagnosis.
            if quarantine_status(&entry.path(), &original, &database_path, failure_receipts)?
                == Some(true)
            {
                remove(&entry.path(), &original, &directory);
            }
            continue;
        }
        if !name.starts_with(QUARANTINE_PREFIX) {
            continue;
        }
        let path = entry.path();
        let directory = open_quarantine_directory(&path)?;
        // A directory without a readable receipt counts toward nothing and
        // stays (for example a quarantine still being prepared).
        let Ok(receipt) = fs::symlink_metadata(path.join(QUARANTINE_PREPARED)) else {
            continue;
        };
        let Ok(written) = receipt.modified() else {
            continue;
        };
        if !receipt.is_file() {
            continue;
        }
        let Some(finished) = quarantine_status(&path, &path, &database_path, failure_receipts)?
        else {
            continue;
        };
        if identity(&open_quarantine_directory(&path)?)? != identity(&directory)? {
            continue;
        }
        quarantines.push((written, path, finished));
    }
    // Newest first; ties broken by name so the order is total.
    quarantines.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
    let mut pruned = Vec::new();
    for (written, path, finished) in quarantines.into_iter().skip(keep) {
        let old_enough = now.duration_since(written).is_ok_and(|age| age >= min_age);
        if !finished || !old_enough {
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        let mut aside = std::ffi::OsString::from(QUARANTINE_PRUNING_PREFIX);
        aside.push(name.to_string_lossy().trim_start_matches(QUARANTINE_PREFIX));
        let aside = parent.join(aside);
        // Discovery selects work, not deletion authority. Recheck one selected
        // candidate under a retained descriptor; never hold a descriptor for
        // every accumulated run while sorting or waiting to remove siblings.
        let directory = open_quarantine_directory(&path)?;
        if fs::symlink_metadata(path.join(QUARANTINE_PREPARED))?.modified()? != written
            || quarantine_status(&path, &path, &database_path, failure_receipts)? != Some(true)
            || identity(&open_quarantine_directory(&path)?)? != identity(&directory)?
        {
            tracing::warn!(
                dir = %path.display(),
                "WAL-index quarantine evidence changed; directory is retained"
            );
            continue;
        }
        // An unproven interrupted prune may already occupy this name. Keep
        // both directories rather than replacing even an empty destination.
        if let Err(error) = quarantine_name(&path, &aside) {
            tracing::warn!(dir = %path.display(), %error, "could not set aside old WAL-index quarantine");
            continue;
        }
        remove(&aside, &path, &directory);
        pruned.push(path);
    }
    Ok(pruned)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    use crate::franken_sync::tests::run_recovery_test_in_subprocess;
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    use crate::franken_sync::{Connection, SqliteValue, compat};

    const CRASH_STAGE_ENV: &str = "BR_TEST_507_CRASH_STAGE";

    thread_local! {
        static FAILURE_STAGE: std::cell::Cell<Option<&'static str>> =
            const { std::cell::Cell::new(None) };
    }

    pub(super) fn fail_at_recovery_boundary(stage: &str) -> io::Result<()> {
        if FAILURE_STAGE.get() == Some(stage) {
            return Err(io::Error::other(format!("injected failure at {stage}")));
        }
        Ok(())
    }

    // Only compiled into the unit-test binary. exit() intentionally bypasses
    // every Rust destructor: this tests restart after process loss, not an
    // ordinary error return with a conveniently running cleanup path.
    pub(super) fn crash_at_recovery_boundary(stage: &str) {
        if std::env::var(CRASH_STAGE_ENV).as_deref() == Ok(stage) {
            std::process::exit(86);
        }
    }

    fn wal_header(page_size: u32, big_endian: bool) -> [u8; 32] {
        let mut header = [0; 32];
        let magic: u32 = if big_endian { 0x377f_0683 } else { 0x377f_0682 };
        header[..4].copy_from_slice(&magic.to_be_bytes());
        header[4..8].copy_from_slice(&3_007_000_u32.to_be_bytes());
        header[8..12].copy_from_slice(&page_size.to_be_bytes());
        header[16..24].copy_from_slice(&[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        let sum = checksum(&header[..24], [0, 0], big_endian);
        header[24..28].copy_from_slice(&sum[0].to_be_bytes());
        header[28..32].copy_from_slice(&sum[1].to_be_bytes());
        header
    }

    fn poison() -> [u8; 96] {
        let mut header = [0; 48];
        header[..4].copy_from_slice(&3_007_000_u32.to_ne_bytes());
        header[12] = 1;
        let mut both = [0; 96];
        both[..48].copy_from_slice(&header);
        both[48..].copy_from_slice(&header);
        both
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, FileIdentity) {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("beads.db");
        let mut main = vec![0; 4096];
        main[..16].copy_from_slice(b"SQLite format 3\0");
        main[16..18].copy_from_slice(&4096_u16.to_be_bytes());
        fs::write(&db, main).unwrap();
        fs::write(sidecar(&db, "-wal"), wal_header(4096, false)).unwrap();
        fs::write(sidecar(&db, "-shm"), poison()).unwrap();
        let id = identity(&File::open(&db).unwrap()).unwrap();
        (temp, db, id)
    }

    fn payload(db: &Path) -> [Vec<u8>; 3] {
        ["", "-wal", "-shm"].map(|suffix| fs::read(sidecar(db, suffix)).unwrap())
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        windows
    ))]
    #[test]
    fn replacement_exclusion_refuses_native_and_cooperative_peers() {
        #[cfg(unix)]
        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::replacement_exclusion_refuses_native_and_cooperative_peers",
        ) {
            return;
        }
        for native_peer in [false, true] {
            let (_temp, db, id) = fixture();
            let before = payload(&db);
            let native = native_peer
                .then(|| RecoveryLock::acquire(open_regular(&db, true).unwrap()).unwrap());
            let cooperative =
                (!native_peer).then(|| crate::sync::DatabaseOpenerLease::register(&db).unwrap());
            let error = DatabaseReplacementExclusion::acquire(&db, id).unwrap_err();
            assert!(matches!(error, crate::BeadsError::SyncConflict { .. }));
            assert_eq!(payload(&db), before);
            assert!(!sidecar(&db, "-fsqlite-ns-use").exists());
            drop(native);
            drop(cooperative);

            let guard = DatabaseReplacementExclusion::acquire(&db, id).unwrap();
            guard.verify_path(&db, id).unwrap();
            assert!(matches!(
                RecoveryLock::acquire(open_regular(&db, true).unwrap()),
                Err(TryLockError::WouldBlock)
            ));
            assert!(
                PendingNamespaceOpen::begin(&db, NamespaceOpenIntent::ReservedExclusive).is_err()
            );
            assert_eq!(payload(&db), before);
            drop(guard);
            let retry = DatabaseReplacementExclusion::acquire(&db, id).unwrap();
            retry.verify_path(&db, id).unwrap();
            drop(retry);
            assert!(RecoveryLock::acquire(open_regular(&db, true).unwrap()).is_ok());
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    #[test]
    fn replacement_exclusion_retains_both_inodes_through_exchange_and_rollback() {
        use rustix::fs::{CWD, RenameFlags, renameat_with};

        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::replacement_exclusion_retains_both_inodes_through_exchange_and_rollback",
        ) {
            return;
        }

        let (_temp, db, original_id) = fixture();
        let original = fs::read(&db).unwrap();
        let candidate = db.with_file_name("candidate.db");
        fs::write(&candidate, b"distinct candidate generation").unwrap();
        let candidate_id = identity(&File::open(&candidate).unwrap()).unwrap();
        let original_alias = db.with_file_name("original-alias.db");
        let candidate_alias = db.with_file_name("candidate-alias.db");
        fs::hard_link(&db, &original_alias).unwrap();
        fs::hard_link(&candidate, &candidate_alias).unwrap();
        let peer =
            RecoveryLock::acquire(open_regular_file(&original_alias, true).unwrap()).unwrap();
        let error = DatabaseReplacementExclusion::acquire(&db, original_id).unwrap_err();
        assert!(matches!(error, crate::BeadsError::SyncConflict { .. }));
        assert_eq!(fs::read(&original_alias).unwrap(), original);
        assert!(!sidecar(&db, "-fsqlite-ns-use").exists());
        drop(peer);
        let mut guard = DatabaseReplacementExclusion::acquire(&db, original_id).unwrap();
        guard.retain_candidate(&candidate, candidate_id).unwrap();
        let ledger = fs::read(sidecar(&db, "-fsqlite-ns-use")).unwrap();

        renameat_with(CWD, &db, CWD, &candidate, RenameFlags::EXCHANGE).unwrap();
        guard.verify_path(&db, candidate_id).unwrap();
        guard.verify_path(&candidate, original_id).unwrap();
        guard.verify_path(&original_alias, original_id).unwrap();
        guard.verify_path(&candidate_alias, candidate_id).unwrap();
        assert_eq!(fs::read(&original_alias).unwrap(), original);
        assert_eq!(
            fs::read(&candidate_alias).unwrap(),
            b"distinct candidate generation"
        );
        assert!(guard.verify_path(&db, original_id).is_err());
        // Re-entry must keep the already-held inode instead of trying a second
        // native lock on it through its new name and conflicting with itself.
        guard.retain_candidate(&db, candidate_id).unwrap();
        guard.retain_candidate(&candidate, original_id).unwrap();
        for path in [&db, &candidate, &original_alias, &candidate_alias] {
            assert!(matches!(
                RecoveryLock::acquire(open_regular_file(path, true).unwrap()),
                Err(TryLockError::WouldBlock)
            ));
        }
        for path in [&db, &candidate] {
            assert!(
                PendingNamespaceOpen::begin(path, NamespaceOpenIntent::ReservedExclusive).is_err()
            );
        }

        renameat_with(CWD, &db, CWD, &candidate, RenameFlags::EXCHANGE).unwrap();
        guard.verify_path(&db, original_id).unwrap();
        guard.verify_path(&candidate, candidate_id).unwrap();
        assert_eq!(fs::read(&db).unwrap(), original);
        assert_eq!(fs::read(&original_alias).unwrap(), original);
        assert_eq!(fs::read(sidecar(&db, "-fsqlite-ns-use")).unwrap(), ledger);
        drop(guard);
        let mut resumed = DatabaseReplacementExclusion::acquire(&db, original_id).unwrap();
        resumed.retain_candidate(&candidate, candidate_id).unwrap();
        resumed.verify_path(&db, original_id).unwrap();
        resumed.verify_path(&candidate, candidate_id).unwrap();
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    #[test]
    fn replacement_exclusion_conflicts_with_engine_alias_shared_locks() {
        use fsqlite_types::flags::VfsOpenFlags;
        use fsqlite_types::{Cx, LockLevel};
        use fsqlite_vfs::{UnixVfs, Vfs, VfsFile};

        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::replacement_exclusion_conflicts_with_engine_alias_shared_locks",
        ) {
            return;
        }

        let (_temp, db, id) = fixture();
        let alias = db.with_file_name("engine-alias.db");
        fs::hard_link(&db, &alias).unwrap();
        let before = payload(&db);
        let cx = Cx::new();
        let (mut peer, _) = UnixVfs::new()
            .open(
                &cx,
                Some(&alias),
                VfsOpenFlags::MAIN_DB | VfsOpenFlags::READWRITE,
            )
            .unwrap();
        peer.lock(&cx, LockLevel::Shared).unwrap();
        let error = DatabaseReplacementExclusion::acquire(&db, id).unwrap_err();
        assert!(matches!(error, crate::BeadsError::SyncConflict { .. }));
        assert_eq!(payload(&db), before);
        peer.unlock(&cx, LockLevel::None).unwrap();

        let guard = DatabaseReplacementExclusion::acquire(&db, id).unwrap();
        assert!(matches!(
            peer.lock(&cx, LockLevel::Shared),
            Err(FrankenError::Busy)
        ));
        guard.verify_path(&alias, id).unwrap();
        drop(guard);
        peer.lock(&cx, LockLevel::Shared).unwrap();
        peer.unlock(&cx, LockLevel::None).unwrap();
        peer.close(&cx).unwrap();
        assert_eq!(payload(&db), before);
        assert_eq!(fs::read(alias).unwrap(), before[0]);
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        windows
    ))]
    #[test]
    fn replacement_candidate_refusal_keeps_live_exclusion() {
        #[cfg(unix)]
        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::replacement_candidate_refusal_keeps_live_exclusion",
        ) {
            return;
        }
        let (_temp, db, id) = fixture();
        let before = payload(&db);
        let candidate = db.with_file_name("invalid-candidate.db");
        fs::write(&candidate, b"candidate whose ledger cannot be admitted").unwrap();
        let candidate_id = identity(&File::open(&candidate).unwrap()).unwrap();
        let namespace = PendingNamespaceOpen::begin(&candidate, NamespaceOpenIntent::Shared)
            .unwrap()
            .bind(candidate_id)
            .unwrap();
        namespace.finish_bootstrap().unwrap();
        drop(namespace);
        let use_path = sidecar(&candidate, "-fsqlite-ns-use");
        let invalid = b"invalid candidate namespace transition evidence must remain unchanged";
        fs::write(&use_path, invalid).unwrap();
        let mut guard = DatabaseReplacementExclusion::acquire(&db, id).unwrap();
        let error = guard
            .retain_candidate(&candidate, candidate_id)
            .unwrap_err();
        assert!(error.to_string().contains("copied fsqlite namespace"));
        guard.verify_path(&db, id).unwrap();
        assert!(matches!(
            RecoveryLock::acquire(open_regular(&db, true).unwrap()),
            Err(TryLockError::WouldBlock)
        ));
        assert!(PendingNamespaceOpen::begin(&db, NamespaceOpenIntent::ReservedExclusive).is_err());
        assert_eq!(payload(&db), before);
        assert_eq!(fs::read(&use_path).unwrap(), invalid);
        assert!(guard.verify_path(&candidate, candidate_id).is_err());
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        windows
    ))]
    #[test]
    fn replacement_exclusion_refuses_live_and_unfinished_namespaces() {
        #[cfg(unix)]
        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::replacement_exclusion_refuses_live_and_unfinished_namespaces",
        ) {
            return;
        }
        for state in ["live", "malformed", "prepared"] {
            let (_temp, db, id) = fixture();
            let binding = PendingNamespaceOpen::begin(&db, NamespaceOpenIntent::Shared)
                .unwrap()
                .bind(id)
                .unwrap();
            binding.finish_bootstrap().unwrap();
            let binding = (state == "live").then_some(binding);
            let use_path = sidecar(&db, "-fsqlite-ns-use");
            if state == "malformed" {
                fs::write(
                    &use_path,
                    b"unrecognized namespace transition evidence must remain unchanged",
                )
                .unwrap();
            } else if state == "prepared" {
                let transition =
                    fsqlite_vfs::namespace::begin_database_namespace_generation_transition(&db, id)
                        .unwrap();
                drop(transition);
            }
            let before = payload(&db);
            let ledger = fs::read(&use_path).unwrap();
            let error = DatabaseReplacementExclusion::acquire(&db, id).unwrap_err();
            if state == "live" {
                assert!(matches!(error, crate::BeadsError::SyncConflict { .. }));
            } else {
                assert!(
                    error.to_string().contains("copied fsqlite namespace"),
                    "{state}: {error}"
                );
            }
            assert_eq!(payload(&db), before, "{state}");
            assert_eq!(fs::read(&use_path).unwrap(), ledger, "{state}");
            drop(binding);
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        windows
    ))]
    #[test]
    fn replacement_exclusion_accepts_completed_copied_ledgers_without_rewriting_them() {
        #[cfg(unix)]
        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::replacement_exclusion_accepts_completed_copied_ledgers_without_rewriting_them",
        ) {
            return;
        }
        for ledger_state in ["base", "completed", "short_bootstrap"] {
            let (_temp, db, old_id) = fixture();
            let binding = PendingNamespaceOpen::begin(&db, NamespaceOpenIntent::Shared)
                .unwrap()
                .bind(old_id)
                .unwrap();
            binding.finish_bootstrap().unwrap();
            drop(binding);
            if ledger_state == "completed" {
                let mut transition =
                    fsqlite_vfs::namespace::begin_database_namespace_generation_transition(
                        &db, old_id,
                    )
                    .unwrap();
                transition.finish().unwrap();
            } else if ledger_state == "short_bootstrap" {
                // The engine deliberately admits torn bootstrap headers of
                // at most 40 bytes. Preserve that contract while retaining
                // every original byte; transition tails are tested above.
                fs::write(sidecar(&db, "-fsqlite-ns-use"), b"torn bootstrap").unwrap();
            }
            let before = payload(&db);
            let retained = db.with_file_name("retained-original.db");
            fs::rename(&db, &retained).unwrap();
            fs::copy(&retained, &db).unwrap();
            let current_id = identity(&File::open(&db).unwrap()).unwrap();
            assert_ne!(current_id, old_id);
            let ledger = fs::read(sidecar(&db, "-fsqlite-ns-use")).unwrap();

            let guard = DatabaseReplacementExclusion::acquire(&db, current_id).unwrap();
            guard.verify_path(&db, current_id).unwrap();
            assert_eq!(payload(&db), before);
            assert_eq!(fs::read(sidecar(&db, "-fsqlite-ns-use")).unwrap(), ledger);
            drop(guard);
            // Ordinary writable admission can bind the installed generation
            // after the guard drops; no new durable transition must be healed.
            let reopened = PendingNamespaceOpen::begin(&db, NamespaceOpenIntent::Shared)
                .unwrap()
                .bind_replacing_quiescent_record(current_id)
                .unwrap();
            reopened.finish_bootstrap().unwrap();
            assert_eq!(reopened.identity(), current_id);
        }
    }

    #[cfg(windows)]
    #[test]
    fn replacement_windows_size_boundary_never_overlaps_native_lock_bytes() {
        // Inspect lengths without allocating a multi-gigabyte fixture. Exactly
        // 1 GiB ends before SQLite's first mandatory lock byte.
        for length in [0, 4096, 0x3fff_ffff, 0x4000_0000] {
            require_replacement_payload_below_mandatory_lock(length).unwrap();
        }
        for length in [0x4000_0001, u64::MAX] {
            let error = require_replacement_payload_below_mandatory_lock(length).unwrap_err();
            assert!(error.to_string().contains("at most 1 GiB"));
        }
    }

    #[test]
    fn recognizes_only_duplicate_initialized_zero_page_headers() {
        for big_endian in [false, true] {
            let wal = wal_header(4096, big_endian);
            assert!(poisoned_headers(&wal, &poison()));
            for offset in [12, 14, 16, 20, 32] {
                let mut changed = poison();
                changed[offset] ^= 1;
                changed[offset + 48] ^= 1;
                assert!(!poisoned_headers(&wal, &changed), "field {offset}");
            }
            let mut torn = poison();
            torn[48] ^= 1;
            assert!(!poisoned_headers(&wal, &torn));
        }
    }

    /// Stock SQLite's unindexed empty index: #507's shape under a valid
    /// native-order header checksum (sqlite3 `walIndexWriteHdr`), computed
    /// for this host's byte order.
    fn stock_empty_index() -> [u8; 96] {
        let mut header: [u8; 48] = poison()[..48].try_into().unwrap();
        header[13] = u8::from(cfg!(target_endian = "big"));
        let sum = checksum(&header[..40], [0, 0], cfg!(target_endian = "big"));
        header[40..44].copy_from_slice(&sum[0].to_ne_bytes());
        header[44..48].copy_from_slice(&sum[1].to_ne_bytes());
        let mut shm = [0; 96];
        shm[..48].copy_from_slice(&header);
        shm[48..].copy_from_slice(&header);
        shm
    }

    #[test]
    fn stock_empty_index_is_recognized_only_beside_a_header_only_wal() {
        if cfg!(target_endian = "little") {
            // Byte for byte what stock SQLite 3.51 wrote on a little-endian host.
            assert_eq!(stock_empty_index(), stock_sqlite_header_only_index());
        }
        let (_temp, db, _) = fixture();
        // #507's poison fixture carries no checksum: still poison, not admitted.
        assert!(poisoned_index_present_for_engine(&db, true).unwrap());
        assert!(!stock_empty_probe(&db, true).unwrap());

        fs::write(sidecar(&db, "-shm"), stock_empty_index()).unwrap();
        assert!(!poisoned_index_present_for_engine(&db, true).unwrap());
        assert!(!stale_probe_for_engine(&db, true).unwrap());
        assert!(stock_empty_probe(&db, true).unwrap());
        // Where the engine keeps its index in memory, nothing is classified.
        assert!(!stock_empty_probe(&db, false).unwrap());

        for (offset, label) in [(0, "version"), (40, "checksum"), (48, "torn copy")] {
            let mut changed = stock_empty_index();
            changed[offset] ^= 1;
            if offset != 48 {
                changed[offset + 48] ^= 1;
            }
            fs::write(sidecar(&db, "-shm"), changed).unwrap();
            assert!(!stock_empty_probe(&db, true).unwrap(), "{label}");
            if offset == 40 {
                assert!(poisoned_index_present_for_engine(&db, true).unwrap());
                assert!(stale_index_present_for_engine(&db, true).unwrap());
            }
        }

        // Any WAL byte past the header (a frame, or part of one) makes the
        // empty index stale; the engine then still requires recovery.
        fs::write(sidecar(&db, "-shm"), stock_empty_index()).unwrap();
        let mut wal = wal_header(4096, false).to_vec();
        wal.push(0);
        fs::write(sidecar(&db, "-wal"), &wal).unwrap();
        assert!(poisoned_index_present_for_engine(&db, true).unwrap());
        assert!(stale_probe_for_engine(&db, true).unwrap());
        assert!(!stock_empty_probe(&db, true).unwrap());
        fs::write(sidecar(&db, "-wal"), one_frame_wal(true, false)).unwrap();
        assert!(poisoned_index_present_for_engine(&db, true).unwrap());
        assert!(stale_probe_for_engine(&db, true).unwrap());
        assert!(!stock_empty_probe(&db, true).unwrap());
        fs::remove_file(sidecar(&db, "-wal")).unwrap();
        assert!(!stock_empty_probe(&db, true).unwrap());
    }

    #[test]
    fn stock_empty_index_is_not_quarantined_even_with_a_live_namespace() {
        let (temp, db, id) = fixture();
        fs::write(sidecar(&db, "-shm"), stock_empty_index()).unwrap();
        let before = payload(&db);
        let _peer =
            PendingNamespaceOpen::begin(&db, NamespaceOpenIntent::ReservedExclusive).unwrap();
        // A valid index must not even request the exclusive recovery locks,
        // let alone replace an index a live reader may have mapped.
        for _ in 0..12 {
            assert!(!quarantine_poisoned_index(db.to_str().unwrap(), id).unwrap());
            assert_eq!(payload(&db), before);
        }
        assert!(fs::read_dir(temp.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(QUARANTINE_PREFIX)
        }));
    }

    #[test]
    fn stock_empty_exemption_handles_wal_byte_order_and_page_sizes() {
        let (_temp, db, _) = fixture();
        fs::write(sidecar(&db, "-shm"), stock_empty_index()).unwrap();
        for big_endian in [false, true] {
            for size in [512, 4096, 65_536] {
                fs::write(sidecar(&db, "-wal"), wal_header(size, big_endian)).unwrap();
                assert!(!probe_for_engine(&db, true).unwrap());
                assert!(!stale_probe_for_engine(&db, true).unwrap());
            }
        }
        fs::write(sidecar(&db, "-shm"), poison()).unwrap();
        assert!(probe_for_engine(&db, true).unwrap());
        assert!(stale_probe_for_engine(&db, true).unwrap());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn prune_keeps_recent_failed_foreign_and_unproven_quarantines() {
        const DAY: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("beads.db");
        let database_path = fs::canonicalize(temp.path())
            .unwrap()
            .join("beads.db")
            .display()
            .to_string();
        let now = std::time::SystemTime::now();
        let index = [7_u8; 96];
        let index_sha = hash_file(&mut {
            let path = temp.path().join("index-for-hash");
            fs::write(&path, index).unwrap();
            File::open(&path).unwrap()
        })
        .unwrap();
        let named = |name: &str| {
            fs::canonicalize(temp.path())
                .unwrap()
                .join(format!("{QUARANTINE_PREFIX}{name}"))
        };
        let completion = |dir: &Path| {
            serde_json::json!({
                "schema_version": "br.wal_index.quarantine.v1",
                "stage": "complete",
                "retained_index": dir.join(QUARANTINED_INDEX).display().to_string(),
            })
        };
        // (name, database, announces marker, writes marker, index bytes, extra file, age)
        let make = |name: &str,
                    database: &str,
                    announced: bool,
                    complete: bool,
                    shm: &[u8],
                    extra: bool,
                    age_days: u32| {
            let dir = named(name);
            fs::create_dir(&dir).unwrap();
            let mut receipt = serde_json::json!({
                "schema_version": "br.wal_index.quarantine.v1",
                "database_path": database,
                "reason": "initialized-zero-page-wal-index",
                "main_sha256": &index_sha,
                "wal_sha256": &index_sha,
                "shm_sha256": &index_sha,
                "retained_index": dir.join(QUARANTINED_INDEX).display().to_string(),
            });
            if announced {
                receipt["completion_marker"] = QUARANTINE_COMPLETE.into();
            }
            fs::write(dir.join(QUARANTINED_INDEX), shm).unwrap();
            if complete {
                fs::write(dir.join(QUARANTINE_COMPLETE), completion(&dir).to_string()).unwrap();
            }
            if extra {
                fs::write(dir.join("stray"), "").unwrap();
            }
            let prepared = dir.join(QUARANTINE_PREPARED);
            fs::write(&prepared, receipt.to_string()).unwrap();
            File::options()
                .write(true)
                .open(&prepared)
                .unwrap()
                .set_modified(now - DAY * age_days)
                .unwrap();
        };
        make("a", &database_path, true, true, &index, false, 1);
        make("b", &database_path, true, true, &index, false, 8);
        make("c", &database_path, true, true, &index, false, 9);
        make("d", &database_path, true, false, &index, false, 10);
        make("e", &database_path, false, false, &index, false, 11);
        make("f", &database_path, false, false, &[8; 96], false, 12);
        make("g", &database_path, false, false, &index, false, 13);
        make("h", "/elsewhere/beads.db", true, true, &index, false, 20);
        make("i", &database_path, false, false, &index, true, 14);
        fs::create_dir(named("j")).unwrap();
        let mut kept = ["a", "b", "d", "f", "g", "h", "i", "j"].map(named).to_vec();

        // Every new negative control is older than both retention gates:
        // it stays because completion is unproven, never just because it is young.
        for (name, bytes) in [("empty-marker", ""), ("truncated-marker", "{\"stage\":")] {
            make(name, &database_path, true, true, &index, false, 15);
            fs::write(named(name).join(QUARANTINE_COMPLETE), bytes).unwrap();
            kept.push(named(name));
        }
        make(
            "duplicate-marker",
            &database_path,
            true,
            true,
            &index,
            false,
            15,
        );
        let duplicate = completion(&named("duplicate-marker")).to_string().replacen(
            '{',
            "{\"stage\":\"failed\",",
            1,
        );
        fs::write(
            named("duplicate-marker").join(QUARANTINE_COMPLETE),
            duplicate,
        )
        .unwrap();
        kept.push(named("duplicate-marker"));
        for (name, field, value) in [
            (
                "unknown-marker-schema",
                "schema_version",
                serde_json::json!("br.wal_index.quarantine.v2"),
            ),
            ("failed-marker-stage", "stage", serde_json::json!("failed")),
            (
                "mismatched-marker-path",
                "retained_index",
                serde_json::json!("/elsewhere/poisoned-shm"),
            ),
            (
                "unknown-marker-field",
                "unreviewed",
                serde_json::json!(true),
            ),
        ] {
            make(name, &database_path, true, true, &index, false, 15);
            let mut marker = completion(&named(name));
            marker[field] = value;
            fs::write(named(name).join(QUARANTINE_COMPLETE), marker.to_string()).unwrap();
            kept.push(named(name));
        }
        make(
            "marked-failure",
            &database_path,
            true,
            true,
            &index,
            false,
            15,
        );
        make(
            "marked-changed",
            &database_path,
            true,
            true,
            &[8; 96],
            false,
            15,
        );
        make("marked-extra", &database_path, true, true, &index, true, 15);
        kept.extend(["marked-failure", "marked-changed", "marked-extra"].map(named));

        for (name, field, value) in [
            (
                "null-announcement",
                "completion_marker",
                serde_json::Value::Null,
            ),
            (
                "unknown-announcement",
                "completion_marker",
                serde_json::json!("future-complete.json"),
            ),
            (
                "unknown-prepared-schema",
                "schema_version",
                serde_json::json!("br.wal_index.quarantine.v2"),
            ),
            (
                "mismatched-prepared-path",
                "retained_index",
                serde_json::json!("/elsewhere/poisoned-shm"),
            ),
        ] {
            make(name, &database_path, true, true, &index, false, 15);
            let prepared = named(name).join(QUARANTINE_PREPARED);
            let mut receipt: serde_json::Value =
                serde_json::from_slice(&fs::read(&prepared).unwrap()).unwrap();
            receipt[field] = value;
            fs::write(&prepared, receipt.to_string()).unwrap();
            File::options()
                .write(true)
                .open(&prepared)
                .unwrap()
                .set_modified(now - DAY * 15)
                .unwrap();
            kept.push(named(name));
        }

        // Restarted prunes still carry paths naming their original quarantine.
        // Only intact proof for this database can resume; an empty prefix-only
        // directory or a partially removed receipt is not deletion authority.
        let staged = |name: &str| {
            fs::canonicalize(temp.path())
                .unwrap()
                .join(format!("{QUARANTINE_PRUNING_PREFIX}{name}"))
        };
        for (name, database, marked) in [
            ("resume-complete", database_path.as_str(), true),
            ("resume-legacy", database_path.as_str(), false),
            ("resume-foreign", "/elsewhere/beads.db", true),
            ("resume-failure", database_path.as_str(), true),
            ("resume-malformed", database_path.as_str(), true),
        ] {
            make(name, database, marked, marked, &index, false, 15);
            if name == "resume-malformed" {
                fs::write(named(name).join(QUARANTINE_COMPLETE), "{").unwrap();
            }
            fs::rename(named(name), staged(name)).unwrap();
        }
        kept.extend(["resume-foreign", "resume-failure", "resume-malformed"].map(staged));
        make(
            "changed-after-scan",
            &database_path,
            true,
            true,
            &index,
            false,
            15,
        );
        fs::rename(named("changed-after-scan"), staged("changed-after-scan")).unwrap();
        let observed = open_quarantine_directory(&staged("changed-after-scan")).unwrap();
        fs::write(staged("changed-after-scan").join(QUARANTINE_COMPLETE), "{}").unwrap();
        assert!(
            !remove_verified_quarantine(
                &staged("changed-after-scan"),
                &named("changed-after-scan"),
                &database_path,
                &[],
                &observed,
            )
            .unwrap(),
            "completion drift after discovery must be rechecked before removal"
        );
        kept.push(staged("changed-after-scan"));

        make(
            "replaced-after-scan",
            &database_path,
            true,
            true,
            &index,
            false,
            15,
        );
        fs::rename(named("replaced-after-scan"), staged("replaced-after-scan")).unwrap();
        let observed = open_quarantine_directory(&staged("replaced-after-scan")).unwrap();
        let previous = temp.path().join("retained-prune-predecessor");
        fs::rename(staged("replaced-after-scan"), &previous).unwrap();
        make(
            "replaced-after-scan",
            &database_path,
            true,
            true,
            &index,
            false,
            15,
        );
        fs::rename(named("replaced-after-scan"), staged("replaced-after-scan")).unwrap();
        assert_ne!(
            identity(&open_quarantine_directory(&staged("replaced-after-scan")).unwrap()).unwrap(),
            identity(&observed).unwrap(),
            "the replacement must be a distinct directory generation"
        );
        assert!(
            !remove_verified_quarantine(
                &staged("replaced-after-scan"),
                &named("replaced-after-scan"),
                &database_path,
                &[],
                &observed,
            )
            .unwrap(),
            "byte-identical replacement evidence must not inherit deletion authority"
        );
        kept.extend([previous, staged("replaced-after-scan")]);
        let leftover = temp.path().join(format!("{QUARANTINE_PRUNING_PREFIX}k"));
        fs::create_dir(&leftover).unwrap();
        kept.push(leftover);
        let malformed_prefix = temp.path().join(QUARANTINE_PRUNING_PREFIX);
        fs::create_dir(&malformed_prefix).unwrap();
        kept.push(malformed_prefix);
        make(
            "staging-collision",
            &database_path,
            true,
            true,
            &index,
            false,
            15,
        );
        fs::create_dir(staged("staging-collision")).unwrap();
        kept.extend([named("staging-collision"), staged("staging-collision")]);
        if !WAL_INDEX_QUARANTINE_SUPPORTED {
            kept.extend([
                named("c"),
                named("e"),
                staged("resume-complete"),
                staged("resume-legacy"),
            ]);
        }
        let failures = ["g", "marked-failure", "resume-failure", "replaced-after-scan"].map(|name| {
            format!(
                "{{\"error\":\"WAL-index quarantine did not complete: x; evidence retained at {}\"}}",
                named(name).display()
            )
        });
        let contents = |dir: &Path| {
            fs::read_dir(dir)
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    (entry.file_name(), fs::read(entry.path()).unwrap())
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let evidence: Vec<_> = kept.iter().map(|dir| (dir, contents(dir))).collect();

        let mut pruned = prune_quarantined_indexes(&db, 2, DAY * 7, now, &failures).unwrap();
        pruned.sort();
        // a and b are the newest two; c (marked) and e (proven legacy) go;
        // d (never marked), f (index changed), g (named by a failure), i
        // (unexpected contents), h (another database) and j (no receipt) stay.
        if WAL_INDEX_QUARANTINE_SUPPORTED {
            assert_eq!(pruned, [named("c"), named("e")]);
            assert!(!named("c").exists() && !named("e").exists());
            assert!(
                !staged("resume-complete").exists(),
                "verified prune resumes"
            );
            assert!(
                !staged("resume-legacy").exists(),
                "verified legacy prune resumes"
            );
        } else {
            assert!(pruned.is_empty(), "unsupported staging retains every run");
        }
        for (dir, before) in &evidence {
            assert!(dir.is_dir(), "{} must be kept", dir.display());
            assert_eq!(contents(dir), *before, "{} changed evidence", dir.display());
        }
        assert!(
            prune_quarantined_indexes(&db, 2, DAY * 7, now, &failures)
                .unwrap()
                .is_empty()
        );
        // Young finished quarantines are kept no matter how many there are.
        assert!(
            prune_quarantined_indexes(&db, 0, DAY * 30, now, &[])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn healthy_salts_and_64k_encoding_are_not_poison() {
        for size in [512_u32, 4096, 65_536] {
            let wal = wal_header(size, false);
            let mut shm = poison();
            let encoded = if size == 65_536 {
                1
            } else {
                u16::try_from(size).unwrap()
            };
            for offset in [0, 48] {
                shm[offset + 14..offset + 16].copy_from_slice(&encoded.to_ne_bytes());
                // Salts must retain the WAL byte order, not native scalar order.
                shm[offset + 32..offset + 40].copy_from_slice(&wal[16..24]);
            }
            assert!(!poisoned_headers(&wal, &shm));
            shm[32] ^= 1;
            shm[80] ^= 1;
            assert!(
                !poisoned_headers(&wal, &shm),
                "salt mismatch alone is not authority"
            );
        }
    }

    #[test]
    fn invalid_wal_headers_are_not_quarantine_evidence() {
        let header = wal_header(4096, false);
        for offset in [0, 4, 8, 16, 24, 31] {
            let mut damaged = header;
            damaged[offset] ^= 1;
            assert!(!poisoned_headers(&damaged, &poison()));
        }
        for size in [0, 1, 256, 513, 131_072] {
            assert!(wal_layout(&wal_header(size, false)).is_err());
        }
    }

    /// The exact index header stock SQLite 3.51 writes after recovering a
    /// header-only (32-byte, zero-frame) WAL: initialized, zero page size,
    /// zero frames, zero salts, plus its own header checksum. It is the #507
    /// byte pattern, produced by any stock SQLite reader of the family (GH #520).
    fn stock_sqlite_header_only_index() -> [u8; 96] {
        let mut shm = poison();
        for offset in [0, 48] {
            shm[offset + 40..offset + 48]
                .copy_from_slice(&[0x38, 0x07, 0x18, 0x06, 0x35, 0x93, 0xdb, 0x09]);
        }
        shm
    }

    /// Write `<parent>/.br-wal-index-<suffix>` with the receipts and retained
    /// index a quarantine of the database `<parent>/<db_name>` leaves:
    /// finished when `complete`, otherwise prepared only. Returns its path.
    pub fn write_quarantine_layout(
        parent: &Path,
        suffix: &str,
        db_name: &str,
        complete: bool,
    ) -> PathBuf {
        let parent = fs::canonicalize(parent).unwrap();
        let dir = parent.join(format!("{QUARANTINE_PREFIX}{suffix}"));
        fs::create_dir(&dir).unwrap();
        let index = poison();
        fs::write(dir.join(QUARANTINED_INDEX), index).unwrap();
        let index_sha = hash_file(&mut File::open(dir.join(QUARANTINED_INDEX)).unwrap()).unwrap();
        let retained_index = dir.join(QUARANTINED_INDEX).display().to_string();
        let receipt = serde_json::json!({
            "schema_version": "br.wal_index.quarantine.v1",
            "database_path": parent.join(db_name).display().to_string(),
            "reason": "initialized-zero-page-wal-index",
            "main_sha256": &index_sha,
            "wal_sha256": &index_sha,
            "shm_sha256": &index_sha,
            "retained_index": &retained_index,
            "completion_marker": QUARANTINE_COMPLETE,
        });
        fs::write(dir.join(QUARANTINE_PREPARED), receipt.to_string()).unwrap();
        if complete {
            let completion = serde_json::json!({
                "schema_version": "br.wal_index.quarantine.v1",
                "stage": "complete",
                "retained_index": &retained_index,
            });
            fs::write(dir.join(QUARANTINE_COMPLETE), completion.to_string()).unwrap();
        }
        dir
    }

    /// Lay out the GH #520 reporter's family at `db`: a main file, a 32-byte
    /// header-only WAL, and the index stock SQLite leaves beside it.
    pub fn write_stock_header_only_family(db: &Path) {
        let mut main = vec![0; 4096];
        main[..16].copy_from_slice(b"SQLite format 3\0");
        main[16..18].copy_from_slice(&4096_u16.to_be_bytes());
        fs::write(db, main).unwrap();
        fs::write(sidecar(db, "-wal"), wal_header(4096, false)).unwrap();
        fs::write(sidecar(db, "-shm"), stock_empty_index()).unwrap();
    }

    /// The pinned engine must admit both reads and the first write through
    /// stock's unindexed empty header (fsqlite GH#431/GH#443, br GH#555).
    /// BusyRecovery is no longer an acceptable outcome for this valid state.
    #[cfg(unix)]
    #[test]
    fn engine_reaction_to_stock_header_only_index() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("stock.db");
        let path = db.to_string_lossy().into_owned();
        let conn = crate::franken_sync::Connection::open(path.clone()).unwrap();
        conn.execute("PRAGMA journal_mode=WAL").unwrap();
        conn.execute("CREATE TABLE t(x)").unwrap();
        conn.execute("INSERT INTO t VALUES (1)").unwrap();
        conn.close().unwrap();
        let install_stock_family = || {
            fs::write(sidecar(&db, "-wal"), wal_header(4096, false)).unwrap();
            // A full 32 KiB region as stock leaves it: the header copies,
            // then reader mark 0 at zero and marks 1..=4 unused.
            let mut shm = vec![0_u8; 32 * 1024];
            shm[..96].copy_from_slice(&stock_empty_index());
            shm[104..120].fill(0xFF);
            fs::write(sidecar(&db, "-shm"), shm).unwrap();
        };
        let count = |conn: &crate::franken_sync::Connection| {
            conn.query_row("SELECT count(*) FROM t")
                .map(|row| row.get(0).and_then(SqliteValue::as_integer))
        };

        install_stock_family();
        assert!(stock_empty_index_present(&db).unwrap());
        let read_only = crate::franken_sync::compat::open_with_flags(
            &path,
            crate::franken_sync::compat::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        assert_eq!(count(&read_only).unwrap(), Some(1));
        read_only.close().unwrap();

        // A writable open must bind the first commit, without quarantine.
        install_stock_family();
        let conn = crate::franken_sync::Connection::open(path.clone()).unwrap();
        assert_eq!(count(&conn).unwrap(), Some(1));
        conn.execute("INSERT INTO t VALUES (2)").unwrap();
        conn.close().unwrap();
        let read_only = crate::franken_sync::compat::open_with_flags(
            &path,
            crate::franken_sync::compat::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        assert_eq!(count(&read_only).unwrap(), Some(2));
        read_only.close().unwrap();
    }

    #[test]
    fn private_index_engine_never_reports_or_quarantines_the_on_disk_index() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("beads.db");
        write_stock_header_only_family(&db);
        assert!(!probe_for_engine(&db, true).unwrap());
        // Preserve the platform negative control with an actually malformed
        // index, not the valid stock empty header now admitted on Unix too.
        fs::write(sidecar(&db, "-shm"), poison()).unwrap();
        let before = payload(&db);
        // An engine that maps -shm (Unix) reads these bytes: #507 unchanged.
        assert!(probe_for_engine(&db, true).unwrap());
        // An engine that keeps its index in private memory (Windows) never
        // reads them, so they are neither evidence nor quarantine authority.
        assert!(!probe_for_engine(&db, false).unwrap());
        assert!(!poisoned_index_present_for_engine(&db, false).unwrap());
        assert_eq!(poisoned_index_present(&db).unwrap(), cfg!(unix));
        assert_eq!(payload(&db), before);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 3);
    }

    /// A settled index that describes `wal` exactly, as a maintaining engine
    /// leaves it: initialized, matching page size, byte order and salts.
    fn index_describing(wal: &[u8; 32], max_frame: u32) -> [u8; 96] {
        let (page_size, big_endian) = wal_layout(wal).unwrap();
        let encoded = if page_size == 65_536 {
            1
        } else {
            u16::try_from(page_size).unwrap()
        };
        let mut header = [0; 48];
        header[..4].copy_from_slice(&3_007_000_u32.to_ne_bytes());
        header[8..12].copy_from_slice(&0x4a_u32.to_ne_bytes());
        header[12] = 1;
        header[13] = u8::from(big_endian);
        header[14..16].copy_from_slice(&encoded.to_ne_bytes());
        header[16..20].copy_from_slice(&max_frame.to_ne_bytes());
        header[32..40].copy_from_slice(&wal[16..24]);
        header[40..48].copy_from_slice(&[0xA5; 8]);
        let mut both = [0; 96];
        both[..48].copy_from_slice(&header);
        both[48..].copy_from_slice(&header);
        both
    }

    #[test]
    fn stale_index_shapes_are_recognized_and_healthy_ones_are_not() {
        for big_endian in [false, true] {
            for size in [4096_u32, 65_536] {
                let wal = wal_header(size, big_endian);
                let healthy = index_describing(&wal, 0);
                assert!(!stale_headers(&wal, &healthy, 0), "healthy {size}");
                assert!(!stale_headers(&wal, &index_describing(&wal, 3), 3));
                assert!(!stale_headers(&wal, &index_describing(&wal, 2), 3));

                // br 0.6.0: the engine never wrote the header at all.
                assert!(stale_headers(&wal, &[0; 96], 0), "never initialized");

                // Another WAL generation: salts from a WAL since restarted.
                let mut other_generation = healthy;
                other_generation[32] ^= 1;
                other_generation[80] ^= 1;
                assert!(stale_headers(&wal, &other_generation, 0));

                // More frames indexed than the WAL holds.
                assert!(stale_headers(&wal, &index_describing(&wal, 4), 3));

                // Page size or checksum byte order disagreeing with the WAL.
                let mut wrong_size = healthy;
                wrong_size[14..16].copy_from_slice(&512_u16.to_ne_bytes());
                wrong_size[62..64].copy_from_slice(&512_u16.to_ne_bytes());
                assert!(stale_headers(&wal, &wrong_size, 0));
                let mut wrong_order = healthy;
                wrong_order[13] ^= 1;
                wrong_order[61] ^= 1;
                assert!(stale_headers(&wal, &wrong_order, 0));

                // #507's poison is also unusable read-only (zero page size).
                assert!(stale_headers(&wal, &poison(), 0));
            }
        }
    }

    #[test]
    fn torn_headers_and_invalid_wals_are_left_to_the_engine() {
        let wal = wal_header(4096, false);
        // A header mid-update (copies differ) is not a settled verdict.
        let mut torn = [0; 96];
        torn[48..].copy_from_slice(&index_describing(&wal, 0)[48..]);
        assert!(!stale_headers(&wal, &torn, 0));
        let mut torn_salt = index_describing(&wal, 0);
        torn_salt[32] ^= 1;
        assert!(!stale_headers(&wal, &torn_salt, 0));
        // An unknown isInit value is not ours to classify.
        let mut odd = index_describing(&wal, 0);
        odd[12] = 2;
        odd[60] = 2;
        assert!(!stale_headers(&wal, &odd, 0));
        // Without a valid WAL header there is nothing to compare against.
        for offset in [0, 8, 24] {
            let mut damaged = wal;
            damaged[offset] ^= 1;
            assert!(!stale_headers(&damaged, &[0; 96], 0));
        }
    }

    #[test]
    fn stale_probe_reads_the_real_family_and_never_mutates_it() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("beads.db");
        let mut main = vec![0; 4096];
        main[..16].copy_from_slice(b"SQLite format 3\0");
        main[16..18].copy_from_slice(&4096_u16.to_be_bytes());
        fs::write(&db, main).unwrap();
        let wal = wal_header(4096, false);
        fs::write(sidecar(&db, "-wal"), wal).unwrap();

        // No index at all is the missing-index case, not a stale one.
        assert!(!stale_probe_for_engine(&db, true).unwrap());

        // br 0.6.0 leaves a 32 KiB -shm whose header was never written.
        let mut legacy = vec![0_u8; 32 * 1024];
        legacy[108..120].fill(0xFF);
        fs::write(sidecar(&db, "-shm"), &legacy).unwrap();
        let before = payload(&db);
        assert!(stale_probe_for_engine(&db, true).unwrap());
        assert_eq!(stale_index_present(&db).unwrap(), cfg!(unix));
        // An engine with a private index never reads these bytes (GH #520).
        assert!(!stale_probe_for_engine(&db, false).unwrap());
        assert!(!stale_index_present_for_engine(&db, false).unwrap());
        assert_eq!(payload(&db), before);

        // The frame count comes from the WAL length: one full frame admits
        // mxFrame = 1, a trailing partial frame does not count.
        let mut healthy = index_describing(&wal, 1);
        fs::write(sidecar(&db, "-shm"), healthy).unwrap();
        let mut one_frame = wal.to_vec();
        one_frame.extend(vec![0; 4096 + 24]);
        fs::write(sidecar(&db, "-wal"), &one_frame).unwrap();
        assert!(!stale_probe_for_engine(&db, true).unwrap());
        one_frame.truncate(32 + 4096);
        fs::write(sidecar(&db, "-wal"), &one_frame).unwrap();
        assert!(stale_probe_for_engine(&db, true).unwrap());
        healthy = index_describing(&wal, 0);
        fs::write(sidecar(&db, "-shm"), healthy).unwrap();
        assert!(!stale_probe_for_engine(&db, true).unwrap());

        // A short WAL or index is never evidence.
        fs::write(sidecar(&db, "-wal"), &wal[..31]).unwrap();
        assert!(!stale_probe_for_engine(&db, true).unwrap());
        fs::write(sidecar(&db, "-wal"), wal).unwrap();
        fs::write(sidecar(&db, "-shm"), [0; 95]).unwrap();
        assert!(!stale_probe_for_engine(&db, true).unwrap());
    }

    /// The engine's reaction to the index br 0.6.0 leaves (GH #521), on a
    /// real database: read-only admission cannot use it, a writable open
    /// rebuilds it in place, and afterwards the probe reports it healthy.
    #[cfg(unix)]
    #[test]
    fn engine_rebuilds_the_legacy_index_on_a_writable_open() {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("legacy.db");
        let path = db.to_string_lossy().into_owned();
        let conn = crate::franken_sync::Connection::open(path.clone()).unwrap();
        conn.execute("PRAGMA journal_mode=WAL").unwrap();
        conn.execute("CREATE TABLE t(x)").unwrap();
        conn.execute("INSERT INTO t VALUES (1)").unwrap();
        conn.close().unwrap();
        // The settled family br 0.6.0 leaves: a header-only WAL beside an
        // index whose header its engine never wrote.
        fs::write(sidecar(&db, "-wal"), wal_header(4096, false)).unwrap();
        let mut legacy = vec![0_u8; 32 * 1024];
        legacy[108..120].fill(0xFF);
        fs::write(sidecar(&db, "-shm"), &legacy).unwrap();
        assert!(stale_probe_for_engine(&db, true).unwrap());

        let count = |conn: &crate::franken_sync::Connection| {
            conn.query_row("SELECT count(*) FROM t")
                .map(|row| row.get(0).and_then(SqliteValue::as_integer))
        };
        // Whatever read-only admission does today, it must not succeed with
        // wrong data; BusyRecovery is the fsqlite 0.4.4 answer.
        match crate::franken_sync::compat::open_with_flags(
            &path,
            crate::franken_sync::compat::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .and_then(|conn| count(&conn))
        {
            Ok(rows) => assert_eq!(rows, Some(1)),
            Err(error) => assert!(
                matches!(error, FrankenError::BusyRecovery),
                "read-only admission failed other than BusyRecovery: {error:?}"
            ),
        }

        let conn = crate::franken_sync::Connection::open(path).unwrap();
        assert_eq!(count(&conn).unwrap(), Some(1));
        conn.close().unwrap();
        assert!(
            !stale_probe_for_engine(&db, true).unwrap(),
            "a writable open must leave an index the probe accepts"
        );
    }

    #[test]
    fn probe_is_bounded_and_observational() {
        let (_temp, db, _) = fixture();
        let before = payload(&db);
        assert!(probe(&db).unwrap());
        assert_eq!(payload(&db), before);
        for bytes in [Vec::new(), vec![0; 31]] {
            fs::write(sidecar(&db, "-wal"), bytes).unwrap();
            assert!(!probe(&db).unwrap());
        }
        assert!(!probe(&db.with_file_name("absent.db")).unwrap());
        fs::write(sidecar(&db, "-wal"), wal_header(4096, false)).unwrap();
        fs::write(sidecar(&db, "-shm"), [0; 95]).unwrap();
        assert!(!probe(&db).unwrap());
    }

    fn one_frame_wal(commit: bool, big_endian: bool) -> Vec<u8> {
        let header = wal_header(4096, big_endian);
        let mut frame = vec![0; 24 + 4096];
        frame[..4].copy_from_slice(&1_u32.to_be_bytes());
        frame[4..8].copy_from_slice(&u32::from(commit).to_be_bytes());
        frame[8..16].copy_from_slice(&header[16..24]);
        let state = checksum(
            &frame[..8],
            [be32(&header[24..28]), be32(&header[28..32])],
            big_endian,
        );
        let state = checksum(&frame[24..], state, big_endian);
        frame[16..20].copy_from_slice(&state[0].to_be_bytes());
        frame[20..24].copy_from_slice(&state[1].to_be_bytes());
        [header.to_vec(), frame].concat()
    }

    /// A WAL of `frames` (page, commit size, salts-of-this-generation) whose
    /// rolling checksum is valid through every frame of this generation.
    fn wal_with_frames(big_endian: bool, frames: &[(u32, u32, bool)]) -> Vec<u8> {
        let header = wal_header(4096, big_endian);
        let mut state = [be32(&header[24..28]), be32(&header[28..32])];
        let mut wal = header.to_vec();
        for &(page, commit, current) in frames {
            let mut frame = vec![0; 24 + 4096];
            frame[..4].copy_from_slice(&page.to_be_bytes());
            frame[4..8].copy_from_slice(&commit.to_be_bytes());
            frame[8..16].copy_from_slice(&header[16..24]);
            if !current {
                frame[8] ^= 0xff;
            }
            frame[24..28].copy_from_slice(&page.to_be_bytes());
            let chained = checksum(&frame[..8], state, big_endian);
            let chained = checksum(&frame[24..], chained, big_endian);
            if current {
                state = chained;
            }
            frame[16..20].copy_from_slice(&chained[0].to_be_bytes());
            frame[20..24].copy_from_slice(&chained[1].to_be_bytes());
            wal.extend_from_slice(&frame);
        }
        wal
    }

    fn scan(db: &Path, wal: &[u8]) -> io::Result<CommittedWalPrefix> {
        fs::write(sidecar(db, "-wal"), wal).unwrap();
        scan_committed_wal(
            &mut File::open(db).unwrap(),
            &mut File::open(sidecar(db, "-wal")).unwrap(),
        )
    }

    /// #507: the quarantine's WAL check follows SQLite's recovery rule rather
    /// than refusing every imperfect tail. Tails SQLite drops (an uncommitted
    /// transaction, a partial last frame, an older generation's frames) never
    /// held a commit a reader saw, so they are dropped and the committed
    /// prefix is kept. Damage the rule would also drop but that cannot be
    /// told apart from lost committed data still refuses.
    #[test]
    fn wal_validation_keeps_the_committed_prefix_and_refuses_ambiguous_damage() {
        let (_temp, db, _) = fixture();
        for big_endian in [false, true] {
            let committed = wal_with_frames(big_endian, &[(1, 0, true), (2, 3, true)]);
            let prefix = scan(&db, &committed).unwrap();
            assert_eq!((prefix.frames, prefix.database_pages), (2, 3));
            assert_eq!(prefix.pages, [1, 2]);
            let stored = &committed[32 + 4120 + 16..32 + 4120 + 24];
            assert_eq!(prefix.checksum, [be32(&stored[..4]), be32(&stored[4..])]);
            assert!(
                validate_wal(
                    &mut File::open(&db).unwrap(),
                    &mut File::open(sidecar(&db, "-wal")).unwrap()
                )
                .is_ok()
            );

            for (tail, label) in [
                (
                    wal_with_frames(big_endian, &[(1, 0, true), (2, 3, true), (3, 0, true)]),
                    "uncommitted",
                ),
                (
                    wal_with_frames(big_endian, &[(1, 0, true), (2, 3, true), (3, 4, false)]),
                    "older generation",
                ),
                (
                    [committed.as_slice(), &[0x5a; 100]].concat(),
                    "partial frame",
                ),
            ] {
                let prefix = scan(&db, &tail).unwrap_or_else(|error| panic!("{label}: {error}"));
                assert_eq!(prefix.frames, 2, "{label}");
                assert_eq!(prefix.pages, [1, 2], "{label}");
            }
            let uncommitted_only =
                scan(&db, &wal_with_frames(big_endian, &[(1, 0, true)])).unwrap();
            assert_eq!(uncommitted_only.frames, 0);
            assert!(uncommitted_only.pages.is_empty());

            let mut corrupt_last = committed.clone();
            corrupt_last[32 + 4120 + 30] ^= 1;
            let mut corrupt_first = committed.clone();
            corrupt_first[32 + 16] ^= 1;
            let resumed = wal_with_frames(big_endian, &[(1, 1, true), (2, 3, false), (3, 3, true)]);
            for (damaged, expected) in [
                (corrupt_last, "fails its checksum"),
                (corrupt_first, "fails its checksum"),
                (resumed, "follows a frame of another"),
                (
                    wal_with_frames(big_endian, &[(0, 1, true)]),
                    "invalid page 0",
                ),
            ] {
                let error = scan(&db, &damaged).unwrap_err();
                assert!(error.to_string().contains(expected), "{error}");
                assert!(
                    validate_wal(
                        &mut File::open(&db).unwrap(),
                        &mut File::open(sidecar(&db, "-wal")).unwrap()
                    )
                    .is_err()
                );
            }
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    #[test]
    fn quarantine_retains_cache_and_preserves_every_payload_byte() {
        // The immediate second quarantine call must see the first call's
        // namespace and OFD locks released. A child that another test thread
        // spawns in between inherits those descriptors until its exec closes
        // them, so run isolated from the parallel parent (BusyRecovery flake).
        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::quarantine_retains_cache_and_preserves_every_payload_byte",
        ) {
            return;
        }
        let (_temp, db, id) = fixture();
        let before = payload(&db);
        assert!(quarantine_poisoned_index(db.to_str().unwrap(), id).unwrap());
        assert_eq!(fs::read(&db).unwrap(), before[0]);
        assert_eq!(fs::read(sidecar(&db, "-wal")).unwrap(), before[1]);
        assert!(!sidecar(&db, "-shm").exists());
        let retained = fs::read_dir(db.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".br-wal-index-")
            })
            .unwrap();
        assert_eq!(fs::read(retained.join("poisoned-shm")).unwrap(), before[2]);
        let receipt: serde_json::Value =
            serde_json::from_slice(&fs::read(retained.join("prepared.json")).unwrap()).unwrap();
        assert_eq!(receipt["schema_version"], "br.wal_index.quarantine.v1");
        assert_eq!(receipt["completion_marker"], QUARANTINE_COMPLETE);
        assert!(retained.join(QUARANTINE_COMPLETE).is_file());
        // Crash after quarantine is restartable: no second quarantine is needed.
        assert!(!quarantine_poisoned_index(db.to_str().unwrap(), id).unwrap());
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    #[test]
    fn quarantine_failure_cleans_only_preparations_without_forensic_state() {
        // The immediate second quarantine call must see the first call's
        // namespace and OFD locks released. A child that another test thread
        // spawns in between inherits those descriptors until its exec closes
        // them, so run isolated from the parallel parent (BusyRecovery flake).
        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::quarantine_failure_cleans_only_preparations_without_forensic_state",
        ) {
            return;
        }
        for stage in [
            "allocated",
            "prepared",
            "rename-result",
            "renamed",
            "durable",
        ] {
            let (temp, db, id) = fixture();
            let before = payload(&db);
            FAILURE_STAGE.set(Some(stage));
            let result = quarantine_poisoned_index(db.to_str().unwrap(), id);
            FAILURE_STAGE.set(None);
            let error = result.expect_err("injected quarantine failure").to_string();
            assert!(
                error.contains(&format!("injected failure at {stage}")),
                "{error}"
            );
            assert_eq!(fs::read(&db).unwrap(), before[0], "main at {stage}");
            assert_eq!(
                fs::read(sidecar(&db, "-wal")).unwrap(),
                before[1],
                "WAL at {stage}"
            );
            let preparations: Vec<_> = fs::read_dir(temp.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".br-wal-index-")
                })
                .collect();
            if matches!(stage, "allocated" | "prepared") {
                assert_eq!(fs::read(sidecar(&db, "-shm")).unwrap(), before[2]);
                assert!(preparations.is_empty(), "{stage}: {preparations:?}");
                assert!(error.contains("temporary preparation removed"), "{error}");
                assert!(!error.contains("evidence retained"), "{error}");
                // A failed preparation leaves the original family available
                // for a subsequent, fully validated recovery attempt.
                assert!(quarantine_poisoned_index(db.to_str().unwrap(), id).unwrap());
            } else {
                assert!(!sidecar(&db, "-shm").exists(), "{stage}");
                assert_eq!(preparations.len(), 1, "{stage}: {preparations:?}");
                assert_eq!(
                    fs::read(preparations[0].join("poisoned-shm")).unwrap(),
                    before[2],
                    "forensic bytes at {stage}"
                );
                assert!(preparations[0].join("prepared.json").is_file());
                assert!(error.contains("evidence retained"), "{error}");
                assert!(!error.contains("temporary preparation removed"), "{error}");
            }
        }
    }

    #[test]
    fn replacement_identity_and_live_engine_namespace_refuse_without_payload_changes() {
        let (_temp, db, id) = fixture();
        let before = payload(&db);
        let peer =
            PendingNamespaceOpen::begin(&db, NamespaceOpenIntent::ReservedExclusive).unwrap();
        assert!(quarantine_poisoned_index(db.to_str().unwrap(), id).is_err());
        assert_eq!(payload(&db), before);
        drop(peer);
        let other = db.with_file_name("other.db");
        fs::write(&other, &before[0]).unwrap();
        let wrong_id = identity(&File::open(other).unwrap()).unwrap();
        assert!(quarantine_poisoned_index(db.to_str().unwrap(), wrong_id).is_err());
        assert_eq!(payload(&db), before);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_and_hardlinked_index_is_never_quarantined() {
        use std::os::unix::fs::symlink;
        let (_temp, db, id) = fixture();
        let shm = sidecar(&db, "-shm");
        let retained = db.with_file_name("original-index");
        fs::rename(&shm, &retained).unwrap();
        symlink(&retained, &shm).unwrap();
        assert!(quarantine_poisoned_index(db.to_str().unwrap(), id).is_err());
        assert_eq!(fs::read(&retained).unwrap(), poison());
        // Preserve the symlink as evidence rather than deleting it in the test.
        fs::rename(&shm, db.with_file_name("retained-symlink")).unwrap();
        fs::hard_link(&retained, &shm).unwrap();
        assert!(quarantine_poisoned_index(db.to_str().unwrap(), id).is_err());
        assert_eq!(fs::read(&retained).unwrap(), poison());
    }

    #[cfg(unix)]
    #[test]
    fn hardlinked_recovery_payloads_remain_refused() {
        for suffix in ["", "-wal", "-shm"] {
            let (_temp, db, id) = fixture();
            let alias = db.with_file_name("retained-recovery-alias");
            fs::hard_link(sidecar(&db, suffix), &alias).unwrap();
            let before = payload(&db);
            let alias_before = fs::read(&alias).unwrap();
            let error = quarantine_poisoned_index(db.to_str().unwrap(), id).unwrap_err();
            assert!(
                error.to_string().contains("hard-linked"),
                "{suffix}: {error}"
            );
            assert_eq!(payload(&db), before);
            assert_eq!(fs::read(&alias).unwrap(), alias_before);
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    #[test]
    fn invalid_wal_tail_refuses_before_quarantining_index() {
        let (_temp, db, id) = fixture();
        let mut wal = one_frame_wal(true, false);
        wal[56] ^= 1;
        fs::write(sidecar(&db, "-wal"), wal).unwrap();
        let before = payload(&db);
        assert!(quarantine_poisoned_index(db.to_str().unwrap(), id).is_err());
        assert_eq!(payload(&db), before);
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    fn tracker_with_uncheckpointed_rows() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("tracker.db");
        let mut connection = Connection::open(db.to_string_lossy().into_owned()).unwrap();
        connection.execute("PRAGMA journal_mode = WAL").unwrap();
        connection.execute("PRAGMA wal_autocheckpoint = 0").unwrap();
        connection
            .execute("CREATE TABLE issues (id TEXT PRIMARY KEY)")
            .unwrap();
        connection
            .execute("CREATE TABLE dependencies (source TEXT, target TEXT)")
            .unwrap();
        connection
            .execute("CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT)")
            .unwrap();
        connection.execute("PRAGMA user_version = 19").unwrap();
        connection
            .execute("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        connection
            .execute("INSERT INTO issues VALUES ('db-only-a'), ('db-only-b'), ('db-only-c')")
            .unwrap();
        connection.execute("INSERT INTO dependencies VALUES ('db-only-a', 'db-only-b'), ('db-only-b', 'db-only-c')").unwrap();
        connection
            .execute("INSERT INTO metadata VALUES ('sync_merge_pending', 'must-remain-blocking')")
            .unwrap();
        connection.close_without_checkpoint_in_place().unwrap();
        drop(connection);
        assert!(fs::metadata(sidecar(&db, "-wal")).unwrap().len() > 32);
        (temp, db)
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    fn poison_tracker(db: &Path) {
        let mut shm = open_regular(&sidecar(db, "-shm"), true).unwrap();
        shm.write_all(&poison()).unwrap();
        shm.sync_all().unwrap();
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    fn assert_tracker_contents(connection: &Connection) {
        assert_eq!(connection.query("SELECT id FROM issues").unwrap().len(), 3);
        assert_eq!(
            connection
                .query("SELECT source FROM dependencies")
                .unwrap()
                .len(),
            2
        );
        let row = connection
            .query_row("SELECT value FROM metadata WHERE key = 'sync_merge_pending'")
            .unwrap();
        assert_eq!(
            row.get(0).and_then(SqliteValue::as_text),
            Some("must-remain-blocking")
        );
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    fn recover_and_close_without_payload_changes(db: &Path) {
        let main_before = fs::read(db).unwrap();
        let wal_before = fs::read(sidecar(db, "-wal")).unwrap();
        let retained = File::open(db).unwrap();
        let recovered = Connection::open_existing_with_expected_identity(
            db.to_string_lossy().into_owned(),
            identity(&retained).unwrap(),
        )
        .unwrap();
        assert_tracker_contents(&recovered);
        recovered.close().unwrap();
        assert_eq!(fs::read(db).unwrap(), main_before);
        assert_eq!(fs::read(sidecar(db, "-wal")).unwrap(), wal_before);
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    #[test]
    fn identity_bound_recovery_preserves_unexported_rows_and_pending_metadata() {
        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::identity_bound_recovery_preserves_unexported_rows_and_pending_metadata",
        ) {
            return;
        }
        let (_temp, db) = tracker_with_uncheckpointed_rows();
        poison_tracker(&db);
        let before = payload(&db);
        // Read-only admission must never quarantine or modify the family.
        match compat::open_with_flags(
            db.to_str().unwrap(),
            compat::OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) {
            Err(FrankenError::BusyRecovery) => {}
            Ok(mut readonly) => {
                assert!(matches!(
                    readonly.query("SELECT id FROM issues"),
                    Err(FrankenError::BusyRecovery)
                ));
                readonly.close_without_checkpoint_in_place().unwrap();
            }
            Err(error) => panic!("unexpected read-only error: {error}"),
        }
        assert_eq!(payload(&db), before);
        let retained = File::open(&db).unwrap();
        let recovered = Connection::open_existing_with_expected_identity(
            db.to_string_lossy().into_owned(),
            identity(&retained).unwrap(),
        )
        .unwrap();
        assert_eq!(recovered.query("SELECT id FROM issues").unwrap().len(), 3);
        assert_eq!(
            recovered
                .query("SELECT source FROM dependencies")
                .unwrap()
                .len(),
            2
        );
        let row = recovered
            .query_row("SELECT value FROM metadata WHERE key = 'sync_merge_pending'")
            .unwrap();
        assert_eq!(
            row.get(0).and_then(SqliteValue::as_text),
            Some("must-remain-blocking")
        );
        assert_eq!(fs::read(&db).unwrap(), before[0]);
        assert_eq!(fs::read(sidecar(&db, "-wal")).unwrap(), before[1]);
        // Doctor calls close(), not the special no-checkpoint method. A
        // reconstructed-cache handle must preserve WAL bytes on that path too.
        recovered.close().unwrap();
        assert_eq!(fs::read(&db).unwrap(), before[0]);
        assert_eq!(fs::read(sidecar(&db, "-wal")).unwrap(), before[1]);
        let mut writer = Connection::open(db.to_string_lossy().into_owned()).unwrap();
        writer
            .execute("INSERT INTO issues VALUES ('writes-work-again')")
            .unwrap();
        writer.close_without_checkpoint_in_place().unwrap();
    }

    /// Edit the first WAL-index header copy, re-seal its native checksum and
    /// mirror it, so a tampered index is caught by its content, not by a
    /// stale checksum.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    fn reseal_index_header(index: &mut [u8], edit: impl FnOnce(&mut [u8])) {
        edit(&mut index[..48]);
        let sum = checksum(&index[..40], [0, 0], cfg!(target_endian = "big"));
        index[40..44].copy_from_slice(&sum[0].to_ne_bytes());
        index[44..48].copy_from_slice(&sum[1].to_ne_bytes());
        index.copy_within(..48, 48);
    }

    /// #507: before a recovered index is published, it must expose exactly
    /// the WAL's committed frames. The engine's own rebuild passes; an index
    /// that hides the last commit, claims a checkpoint that never happened,
    /// maps or hashes a frame wrongly, or binds other salts does not.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    #[test]
    fn recovered_index_verification_requires_every_committed_frame() {
        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::recovered_index_verification_requires_every_committed_frame",
        ) {
            return;
        }
        let (_temp, db) = tracker_with_uncheckpointed_rows();
        poison_tracker(&db);
        assert!(verify_recovered_index(&db).is_err());
        recover_and_close_without_payload_changes(&db);
        verify_recovered_index(&db).unwrap();
        let shm_path = sidecar(&db, "-shm");
        let rebuilt = fs::read(&shm_path).unwrap();
        let frames = u32::from_ne_bytes(rebuilt[16..20].try_into().unwrap());
        assert!(frames > 1, "the fixture commits several WAL frames");
        let first_page = u32::from_ne_bytes(rebuilt[136..140].try_into().unwrap());
        let mut hidden_commit = rebuilt.clone();
        reseal_index_header(&mut hidden_commit, |header| {
            header[16..20].copy_from_slice(&(frames - 1).to_ne_bytes());
        });
        let mut backfilled = rebuilt.clone();
        backfilled[96..100].copy_from_slice(&frames.to_ne_bytes());
        let mut remapped = rebuilt.clone();
        remapped[136..140].copy_from_slice(&(first_page + 1).to_ne_bytes());
        let mut unhashed = rebuilt.clone();
        unhashed[16 * 1024..32 * 1024].fill(0);
        let mut foreign = rebuilt.clone();
        reseal_index_header(&mut foreign, |header| header[32] ^= 1);
        for (index, expected) in [
            (hidden_commit, "exposes"),
            (backfilled, "checkpointed"),
            (remapped, "maps frame 1 "),
            (unhashed, "cannot reach frame 1 "),
            (foreign, "salts"),
        ] {
            fs::write(&shm_path, &index).unwrap();
            let error = verify_recovered_index(&db).unwrap_err();
            assert!(error.to_string().contains(expected), "{expected}: {error}");
        }
        fs::write(&shm_path, &rebuilt).unwrap();
        assert_eq!(
            verify_recovered_index(&db).unwrap(),
            crate::util::hex_encode(&Sha256::digest(&rebuilt))
        );
    }

    /// The page array and hash table of the second and later WAL-index
    /// segments, as the engine writes them, for a WAL past the first segment.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    #[test]
    fn recovered_index_verification_follows_frames_into_later_segments() {
        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::recovered_index_verification_follows_frames_into_later_segments",
        ) {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("large.db");
        let mut connection = Connection::open(db.to_string_lossy().into_owned()).unwrap();
        connection.execute("PRAGMA journal_mode = WAL").unwrap();
        connection.execute("PRAGMA wal_autocheckpoint = 0").unwrap();
        connection
            .execute("CREATE TABLE rows (id INTEGER PRIMARY KEY, body TEXT)")
            .unwrap();
        connection
            .execute("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        // Each autocommit transaction appends at least one frame.
        for id in 0..4_200_i64 {
            connection
                .execute_with_params(
                    "INSERT INTO rows VALUES (?1, ?2)",
                    &[SqliteValue::from(id), SqliteValue::from("x".repeat(64))],
                )
                .unwrap();
        }
        connection.close_without_checkpoint_in_place().unwrap();
        drop(connection);
        fs::rename(sidecar(&db, "-shm"), temp.path().join("retained-shm")).unwrap();
        let main_before = fs::read(&db).unwrap();
        let wal_before = fs::read(sidecar(&db, "-wal")).unwrap();
        let retained = File::open(&db).unwrap();
        let recovered = Connection::open_existing_with_expected_identity(
            db.to_string_lossy().into_owned(),
            identity(&retained).unwrap(),
        )
        .unwrap();
        let count = recovered.query_row("SELECT count(*) FROM rows").unwrap();
        assert_eq!(count.get(0).and_then(SqliteValue::as_integer), Some(4_200));
        recovered.close().unwrap();
        assert_eq!(fs::read(&db).unwrap(), main_before);
        assert_eq!(fs::read(sidecar(&db, "-wal")).unwrap(), wal_before);
        verify_recovered_index(&db).unwrap();
        let shm_path = sidecar(&db, "-shm");
        let rebuilt = fs::read(&shm_path).unwrap();
        let frames = u32::from_ne_bytes(rebuilt[16..20].try_into().unwrap());
        assert!(
            frames > 4_062,
            "only {frames} frames: the WAL must reach segment 1"
        );
        // Frame 4063 is the first entry of segment 1's page array.
        let mut remapped = rebuilt.clone();
        let entry = 32 * 1024;
        let page = u32::from_ne_bytes(remapped[entry..entry + 4].try_into().unwrap());
        remapped[entry..entry + 4].copy_from_slice(&(page + 1).to_ne_bytes());
        fs::write(&shm_path, &remapped).unwrap();
        let error = verify_recovered_index(&db).unwrap_err();
        assert!(error.to_string().contains("maps frame 4063 "), "{error}");
        let mut unhashed = rebuilt.clone();
        unhashed[32 * 1024 + 16 * 1024..64 * 1024].fill(0);
        fs::write(&shm_path, &unhashed).unwrap();
        let error = verify_recovered_index(&db).unwrap_err();
        assert!(
            error.to_string().contains("cannot reach frame 4063 "),
            "{error}"
        );
        fs::write(&shm_path, &rebuilt).unwrap();
        verify_recovered_index(&db).unwrap();
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    #[test]
    fn missing_and_healthy_index_recovery_preserve_wal_on_every_close() {
        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::missing_and_healthy_index_recovery_preserve_wal_on_every_close",
        ) {
            return;
        }
        for missing in [false, true] {
            let (_temp, db) = tracker_with_uncheckpointed_rows();
            if missing {
                fs::rename(sidecar(&db, "-shm"), db.with_file_name("retained-shm")).unwrap();
            }
            // This invocation did not quarantine anything. A second recovery
            // also must not checkpoint the WAL merely because the first one
            // successfully rebuilt the index.
            recover_and_close_without_payload_changes(&db);
            recover_and_close_without_payload_changes(&db);
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    #[test]
    #[ignore = "subprocess worker for recovery_survives_abrupt_process_exit"]
    fn recovery_crash_worker() {
        let db = PathBuf::from(std::env::var_os("BR_TEST_507_CRASH_DATABASE").unwrap());
        let retained = File::open(&db).unwrap();
        let recovered = Connection::open_existing_with_expected_identity(
            db.to_string_lossy().into_owned(),
            identity(&retained).unwrap(),
        )
        .unwrap();
        assert_tracker_contents(&recovered);
        crash_at_recovery_boundary("admitted");
        recovered.close().unwrap();
        panic!("requested crash boundary was not reached");
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    #[test]
    fn recovery_survives_abrupt_process_exit() {
        const WORKER: &str = "franken_sync::wal_index::tests::recovery_crash_worker";
        if run_recovery_test_in_subprocess(
            "franken_sync::wal_index::tests::recovery_survives_abrupt_process_exit",
        ) {
            return;
        }
        for stage in ["prepared", "renamed", "durable", "admitted"] {
            let (_temp, db) = tracker_with_uncheckpointed_rows();
            poison_tracker(&db);
            let before = payload(&db);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    WORKER,
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("BR_TEST_507_CRASH_DATABASE", &db)
                .env(CRASH_STAGE_ENV, stage)
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(86),
                "worker did not reach {stage}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            assert_eq!(fs::read(&db).unwrap(), before[0], "main at {stage}");
            assert_eq!(
                fs::read(sidecar(&db, "-wal")).unwrap(),
                before[1],
                "WAL at {stage}"
            );
            match stage {
                "prepared" => assert_eq!(fs::read(sidecar(&db, "-shm")).unwrap(), before[2]),
                "renamed" | "durable" => assert!(!sidecar(&db, "-shm").exists()),
                "admitted" => assert!(!probe(&db).unwrap()),
                _ => unreachable!(),
            }
            let retained = fs::read_dir(db.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".br-wal-index-")
                })
                .unwrap();
            assert!(retained.join("prepared.json").is_file());
            if stage != "prepared" {
                assert_eq!(fs::read(retained.join("poisoned-shm")).unwrap(), before[2]);
            }
            // Both the restart and a repeated recovery must preserve WAL-only
            // rows. The old per-invocation quarantine flag failed this check
            // after "renamed", "durable", and "admitted".
            recover_and_close_without_payload_changes(&db);
            recover_and_close_without_payload_changes(&db);
            assert_eq!(fs::read(&db).unwrap(), before[0]);
            assert_eq!(fs::read(sidecar(&db, "-wal")).unwrap(), before[1]);
        }
    }
}
