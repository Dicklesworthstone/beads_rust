//! Path validation and allowlist enforcement for sync operations.
//!
//! This module defines the explicit allowlist of files that `br sync` is permitted
//! to touch and provides validation functions to enforce this boundary.
//!
//! # Safety Model
//!
//! The sync allowlist is a critical safety boundary. All sync I/O operations MUST
//! pass through `validate_sync_path()` before performing any file operations.
//!
//! # Allowlist
//!
//! The following paths are permitted for sync operations:
//!
//! | Pattern | Purpose |
//! |---------|---------|
//! | `.beads/*.db` | `SQLite` database files |
//! | `.beads/*.db-wal` | `SQLite` WAL files |
//! | `.beads/*.db-wal-cert` | fsqlite parallel-WAL durability certificates |
//! | `.beads/*.db-wal-cert-head` | fsqlite checkpoint hand-off head |
//! | `.beads/*.db-shm` | `SQLite` shared memory files |
//! | `.beads/*.db-journal` | `SQLite` rollback journals |
//! | `.beads/*.db-fsqlite-ns-gate` | fsqlite multi-process namespace gate |
//! | `.beads/*.db-fsqlite-ns-use` | fsqlite multi-process namespace use-count |
//! | `.beads/*.jsonl` | `JSONL` export files |
//! | `.beads/*.jsonl.tmp` | Temp files for atomic writes |
//! | `.beads/*.jsonl.<pid>.tmp` | PID-scoped temp files for atomic writes |
//! | `.beads/*.jsonl.br-stage.<pid>.<attempt>.tmp` | Disposable Unix export stages |
//! | `.beads/.manifest.json` | Export manifest |
//! | `.beads/metadata.json` | Workspace metadata |
//!
//! # External JSONL Paths
//!
//! The `BEADS_JSONL` environment variable can override the JSONL path.
//! When set to a path outside `.beads/`, sync will refuse to operate unless
//! `--allow-external-jsonl` is explicitly provided.
//!
//! # Git Path Safety
//!
//! Sync operations NEVER access `.git/` directories. This is a hard safety invariant
//! enforced by `validate_no_git_path()`. Even with `--allow-external-jsonl`, git
//! paths are always rejected.
//!
//! # References
//!
//! - `SYNC_SAFETY_INVARIANTS.md`: PC-1, PC-2, PC-3, PC-4, NG-5, NG-6, NGI-1, NGI-3

use crate::error::{BeadsError, Result};
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::{Path, PathBuf};
#[cfg(not(any(unix, windows)))]
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use tracing::{debug, warn};

/// Derive the absolute canonical path of the source repository (the parent of
/// `.beads/`) for the `source_repo_path` field on an issue.
///
/// The value is machine-local: it is stored in the database but never written
/// to `issues.jsonl` (GitHub #528). On Windows the extended-length `\\?\`
/// prefix that `canonicalize` adds is dropped when the path can be spelled
/// without it.
///
/// This lives in the process-free sync boundary because both issue creation
/// and source-path migration need the same path identity without delegating
/// from sync code into a process-capable CLI command module.
#[must_use]
pub fn canonical_source_repo_path(beads_dir: &Path) -> Option<String> {
    let parent = beads_dir.parent()?;
    let parent = if parent.as_os_str().is_empty()
        && beads_dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| matches!(name, ".beads" | "_beads"))
    {
        Path::new(".")
    } else if parent.as_os_str().is_empty() {
        return None;
    } else {
        parent
    };
    let canonical = dunce::canonicalize(parent).ok()?;
    let path_str = canonical.to_string_lossy().into_owned();
    (!path_str.is_empty()).then_some(path_str)
}

fn raw_os_str_sha256(value: &OsStr) -> String {
    let mut hasher = Sha256::new();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        hasher.update(value.as_bytes());
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        for unit in value.encode_wide() {
            hasher.update(unit.to_le_bytes());
        }
    }
    #[cfg(not(any(unix, windows)))]
    hasher.update(value.to_string_lossy().as_bytes());
    crate::util::hex_encode(&hasher.finalize())
}

fn external_path_sha256(path: &Path) -> String {
    raw_os_str_sha256(path.as_os_str())
}

fn external_path_descriptor(path: &Path) -> String {
    format!("<external-path sha256={}>", external_path_sha256(path))
}

/// Files explicitly allowed for sync operations within `.beads/`.
///
/// This list is exhaustive - any file not matching these patterns is rejected.
pub const ALLOWED_EXTENSIONS: &[&str] = &[
    "db",                 // SQLite database
    "db-wal",             // SQLite WAL
    "db-wal-cert",        // fsqlite 0.2+ parallel-WAL durability certificates
    "db-wal-cert-head",   // fsqlite 0.2+ checkpoint hand-off head
    "db-shm",             // SQLite shared memory
    "db-journal",         // SQLite rollback journal
    "db-fsqlite-ns-gate", // fsqlite multi-process namespace gate
    "db-fsqlite-ns-use",  // fsqlite multi-process namespace use-count
    "jsonl",              // JSONL export
    "jsonl.tmp",          // Other temp shapes are checked by is_allowed_jsonl_temp_name
];

/// Files explicitly allowed by exact name within `.beads/`.
pub const ALLOWED_EXACT_NAMES: &[&str] = &[".manifest.json", "metadata.json"];

/// Result of path validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathValidation {
    /// Path is allowed for sync operations.
    Allowed,
    /// Path is outside the beads directory.
    OutsideBeadsDir { path: PathBuf, beads_dir: PathBuf },
    /// Path has a disallowed extension.
    DisallowedExtension { path: PathBuf, extension: String },
    /// Path contains traversal sequences (e.g., `..`).
    TraversalAttempt { path: PathBuf },
    /// Path is a symlink pointing outside the beads directory.
    SymlinkEscape { path: PathBuf, target: PathBuf },
    /// Path failed canonicalization.
    CanonicalizationFailed { path: PathBuf, error: String },
    /// Path exists but is not a regular file.
    NonRegularFile { path: PathBuf },
    /// Path targets git internals (.git directory).
    GitPathAttempt { path: PathBuf },
}

impl PathValidation {
    /// Returns true if the path is allowed.
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }

    /// Returns the rejection reason as a human-readable string.
    #[must_use]
    pub fn rejection_reason(&self) -> Option<String> {
        match self {
            Self::Allowed => None,
            Self::OutsideBeadsDir { path, beads_dir } => Some(format!(
                "Path '{}' is outside the beads directory '{}'",
                path.display(),
                beads_dir.display()
            )),
            Self::DisallowedExtension { path, extension } => Some(format!(
                "Path '{}' has disallowed extension '{}' (allowed: {:?}, plus '*.jsonl.<pid>.tmp' and '*.jsonl.br-stage.<pid>.<attempt>.tmp')",
                path.display(),
                extension,
                ALLOWED_EXTENSIONS
            )),
            Self::TraversalAttempt { path } => Some(format!(
                "Path '{}' contains traversal sequences",
                path.display()
            )),
            Self::SymlinkEscape { path, target } => Some(format!(
                "Symlink '{}' points outside beads directory to '{}'",
                path.display(),
                target.display()
            )),
            Self::CanonicalizationFailed { path, error } => Some(format!(
                "Failed to canonicalize path '{}': {}",
                path.display(),
                error
            )),
            Self::NonRegularFile { path } => {
                Some(format!("Path '{}' must be a regular file", path.display()))
            }
            Self::GitPathAttempt { path } => Some(format!(
                "Path '{}' targets git internals - sync never accesses .git/ (safety invariant NGI-3)",
                path.display()
            )),
        }
    }
}

fn normalize_path_lexically(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            std::path::Component::RootDir => normalized.push(component.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
        }
    }

    Some(normalized)
}

/// Reduces a Windows verbatim spelling (`\\?\C:\…`, `\\?\UNC\server\share\…`)
/// to its plain equivalent without touching the filesystem.
///
/// This is a *comparison* aid only: authority checks never open or traverse
/// through the simplified spelling. Non-verbatim inputs and verbatim device
/// prefixes with no plain equivalent pass through unchanged.
#[cfg(windows)]
fn strip_verbatim_prefix_lexically(path: &Path) -> PathBuf {
    use std::path::{Component, Prefix};

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path.to_path_buf();
    };
    let mut simplified = match prefix.kind() {
        Prefix::VerbatimDisk(disk) => PathBuf::from(format!(r"{}:\", char::from(disk))),
        Prefix::VerbatimUNC(server, share) => {
            let mut unc = std::ffi::OsString::from(r"\\");
            unc.push(server);
            unc.push(r"\");
            unc.push(share);
            PathBuf::from(unc)
        }
        _ => return path.to_path_buf(),
    };
    for component in components {
        match component {
            Component::RootDir => {}
            other => simplified.push(other.as_os_str()),
        }
    }
    simplified
}

/// Whether `candidate` is `ancestor` or lies inside it, ignoring the Windows
/// extended-length (`\\?\`) spelling on either side.
///
/// `dunce::canonicalize` only drops the verbatim prefix when the result is
/// representable as a legacy path, so once a `.beads/` path nears `MAX_PATH`
/// the directory can canonicalize to `C:\…` while a longer file inside it
/// canonicalizes to `\\?\C:\…`; a byte-wise prefix check then rejects a
/// legitimate member as outside the directory (GitHub #462). The comparison
/// stays lexical: nothing here touches the filesystem.
#[cfg(windows)]
pub(crate) fn path_within(candidate: &Path, ancestor: &Path) -> bool {
    candidate.starts_with(ancestor)
        || strip_verbatim_prefix_lexically(candidate)
            .starts_with(strip_verbatim_prefix_lexically(ancestor))
}

/// Off Windows there is no verbatim spelling, so this is `Path::starts_with`.
#[cfg(not(windows))]
#[inline]
pub(crate) fn path_within(candidate: &Path, ancestor: &Path) -> bool {
    candidate.starts_with(ancestor)
}

/// One shared spelling for authority-path comparisons (#413).
///
/// Windows mixes lexically absolute pinned routes
/// (`C:\repo\.beads\issues.jsonl`, possibly through 8.3 short aliases such as
/// `RUNNER~1`) with `fs::canonicalize` products
/// (`\\?\C:\repo\.beads\issues.jsonl`). Byte comparison of those spellings can
/// never succeed even though they name one filesystem object, so every
/// equality or containment decision between a pinned/display route and a
/// canonical one resolves both operands through this function first.
///
/// It deliberately runs at *comparison* time on throwaway copies:
/// [`pin_jsonl_target`]'s no-follow, component-by-component traversal has
/// already rejected reparse routes before any comparison happens, so resolving
/// a copy of the spelling here cannot be steered by one and the pinned
/// traversal itself stays strictly lexical.
///
/// On non-Windows targets this is the identity function, keeping every
/// existing byte-exact comparison untouched.
#[cfg(windows)]
pub(crate) fn comparable_authority_path(path: &Path) -> PathBuf {
    // Full resolution reconciles verbatim prefixes and 8.3 short aliases in
    // one step and is exact: two distinct objects never resolve equal.
    if let Ok(resolved) = dunce::canonicalize(path) {
        return resolved;
    }
    // A missing leaf (first export) still has an existing parent: resolve the
    // parent and re-attach the exact leaf, mirroring the missing-leaf
    // convention of the canonical sidecar authority key.
    if let (Some(parent), Some(leaf)) = (path.parent(), path.file_name())
        && let Ok(resolved_parent) = dunce::canonicalize(parent)
    {
        return resolved_parent.join(leaf);
    }
    // Nothing on disk to witness: fall back to a purely lexical spelling so
    // two references to one never-created route still agree, while genuinely
    // different routes stay distinct.
    let lexical = normalize_path_lexically(path).unwrap_or_else(|| path.to_path_buf());
    strip_verbatim_prefix_lexically(&lexical)
}

/// Non-Windows targets already use one spelling convention per comparison
/// site, so the shared form is the identity and comparisons stay byte-exact.
#[cfg(not(windows))]
#[inline]
pub(crate) fn comparable_authority_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Whether two authority-path spellings name the same filesystem target under
/// the shared comparison convention (#413).
///
/// A byte-equal pair short-circuits without touching the filesystem. A
/// genuinely different pair still compares unequal because both sides resolve
/// through [`comparable_authority_path`], never just one.
pub(crate) fn authority_paths_equivalent(left: &Path, right: &Path) -> bool {
    left == right || comparable_authority_path(left) == comparable_authority_path(right)
}

/// Whether `candidate` is `ancestor` itself or is contained inside it under
/// the shared comparison convention (#413).
///
/// Both operands resolve through [`comparable_authority_path`] before the
/// prefix check, so a Windows verbatim child of a plain directory is
/// contained, while genuinely external paths remain outside.
pub(crate) fn authority_path_within(candidate: &Path, ancestor: &Path) -> bool {
    candidate.starts_with(ancestor)
        || comparable_authority_path(candidate).starts_with(comparable_authority_path(ancestor))
}

/// Canonicalize the `.beads` workspace prefix of an internal JSONL path
/// without dereferencing the leaf or any component below `.beads` (GitHub #639).
///
/// When a workspace is reached through a symlinked ancestor directory (such as
/// `$root/alias -> $root/canonical` with `BEADS_DIR=$root/alias/.beads` and
/// `BEADS_JSONL=$root/alias/.beads/issues.jsonl`), `discover_beads_dir`
/// canonicalizes `beads_dir` to `$root/canonical/.beads`. Keeping the alias
/// prefix on `jsonl_path` caused both the internal containment check and
/// `pin_jsonl_target`'s `O_NOFOLLOW` parent traversal to reject the workspace's
/// own JSONL as external or symlinked.
///
/// Safety invariants preserved:
/// - Paths touching `.git` or containing `..` traversal components are returned
///   unchanged so downstream security guards reject them verbatim.
/// - Only a parent prefix that canonicalizes to `canonical_beads` is rewritten
///   to `canonical_beads`; every component below `.beads` and the leaf filename
///   remain lexical and uncanonicalized so symlinked leaves and internal
///   symlink escapes continue to be rejected.
/// - Paths outside `.beads` are returned unchanged.
pub(crate) fn canonicalize_internal_jsonl_parent(beads_dir: &Path, jsonl_path: &Path) -> PathBuf {
    if !validate_no_git_path(jsonl_path).is_allowed()
        || jsonl_path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return jsonl_path.to_path_buf();
    }

    if path_within(jsonl_path, beads_dir) {
        return jsonl_path.to_path_buf();
    }

    let Ok(canonical_beads) = dunce::canonicalize(beads_dir) else {
        return jsonl_path.to_path_buf();
    };
    if path_within(jsonl_path, &canonical_beads) {
        return jsonl_path.to_path_buf();
    }

    let absolute = if jsonl_path.is_absolute() {
        jsonl_path.to_path_buf()
    } else {
        let Ok(cwd) = std::env::current_dir() else {
            return jsonl_path.to_path_buf();
        };
        cwd.join(jsonl_path)
    };
    let Some(parent) = absolute.parent() else {
        return jsonl_path.to_path_buf();
    };
    let Some(file_name) = absolute.file_name() else {
        return jsonl_path.to_path_buf();
    };

    let mut prefix = PathBuf::new();
    for component in parent.components() {
        prefix.push(component.as_os_str());
        if let Ok(canonical_prefix) = dunce::canonicalize(&prefix)
            && canonical_prefix == canonical_beads
        {
            let remainder = parent
                .strip_prefix(&prefix)
                .unwrap_or_else(|_| Path::new(""));
            let mut rewritten = canonical_beads;
            if !remainder.as_os_str().is_empty() {
                rewritten.push(remainder);
            }
            rewritten.push(file_name);
            return rewritten;
        }
    }

    jsonl_path.to_path_buf()
}

fn symlink_escape_for_existing_ancestor(
    path: &Path,
    beads_dir: &Path,
    canonical_beads: &Path,
) -> Option<PathValidation> {
    for ancestor in path.ancestors() {
        // Only a symlink at or below the beads directory can carry a member
        // *out* of it. A symlinked ancestor above the workspace (macOS `/var`
        // -> `/private/var`, `/tmp` -> `/private/tmp`, a symlinked home) is
        // ordinary filesystem layout: the canonical prefix checks that follow
        // decide those paths, keeping their traversal/outside classification
        // (beads_rust-rr1s).
        if !(path_within(ancestor, beads_dir) || path_within(ancestor, canonical_beads)) {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(ancestor) else {
            continue;
        };

        if !metadata.file_type().is_symlink() {
            continue;
        }

        let target = std::fs::read_link(ancestor)
            .map(|target| resolve_symlink_target_for_validation(ancestor, &target))
            .unwrap_or_else(|_| ancestor.to_path_buf());
        // Judge where the *candidate* lands once this ancestor is followed,
        // not where the ancestor alone points, so an internal symlink whose
        // target is itself inside the beads directory is not misreported.
        let remainder = path
            .strip_prefix(ancestor)
            .unwrap_or_else(|_| Path::new(""));
        let rerooted = target.join(remainder);
        let rerooted = normalize_path_lexically(&rerooted).unwrap_or(rerooted);
        if !path_within(&rerooted, canonical_beads) {
            return Some(PathValidation::SymlinkEscape {
                path: ancestor.to_path_buf(),
                target,
            });
        }
    }

    None
}

fn resolve_symlink_target_for_validation(link_path: &Path, target: &Path) -> PathBuf {
    let anchored = if target.is_absolute() {
        target.to_path_buf()
    } else {
        link_path
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(target)
    };
    let normalized = normalize_path_lexically(&anchored).unwrap_or(anchored);
    dunce::canonicalize(&normalized).unwrap_or(normalized)
}

/// Validates that a path does not target git internals.
///
/// This is a hard safety invariant: sync operations NEVER access `.git/` directories.
/// This check runs regardless of `allow_external` settings.
///
/// # Safety Invariants
///
/// - NGI-1: br sync NEVER executes git subprocess commands
/// - NGI-3: br sync NEVER modifies .git/ directory
///
/// # Returns
///
/// * `PathValidation::Allowed` if path does not target git
/// * `PathValidation::GitPathAttempt` if path contains `.git` component
#[must_use]
pub fn validate_no_git_path(path: &Path) -> PathValidation {
    fn has_git_component(candidate: &Path) -> bool {
        for component in candidate.components() {
            if let std::path::Component::Normal(name) = component
                && name == ".git"
            {
                return true;
            }
        }

        let path_str = candidate.to_string_lossy();
        path_str.contains("/.git/")
            || path_str.contains("\\.git\\")
            || path_str.ends_with("/.git")
            || path_str.ends_with("\\.git")
    }

    // Check raw path first
    if has_git_component(path) {
        return PathValidation::GitPathAttempt {
            path: path.to_path_buf(),
        };
    }

    // Resolve each existing ancestor. The final path or its immediate parent
    // may not exist yet, but a higher symlinked ancestor can still target .git.
    for ancestor in path.ancestors() {
        let Ok(canonical_ancestor) = dunce::canonicalize(ancestor) else {
            continue;
        };
        if has_git_component(&canonical_ancestor) {
            return PathValidation::GitPathAttempt {
                path: canonical_ancestor,
            };
        }
    }

    PathValidation::Allowed
}

/// Validates that a path is allowed for sync operations.
///
/// # Arguments
///
/// * `path` - The path to validate
/// * `beads_dir` - The `.beads` directory path (must be absolute)
///
/// # Returns
///
/// * `PathValidation::Allowed` if the path is permitted
/// * Other variants describing why the path was rejected
///
/// # Logging
///
/// - DEBUG: Logs successful validation with path details
/// - WARN: Logs rejected paths with reason
///
/// # Example
///
/// ```ignore
/// let beads_dir = PathBuf::from("/project/.beads");
/// let result = validate_sync_path(&beads_dir.join("issues.jsonl"), &beads_dir);
/// assert!(result.is_allowed());
/// ```
#[allow(clippy::too_many_lines)]
pub fn validate_sync_path(path: &Path, beads_dir: &Path) -> PathValidation {
    // Log the validation attempt
    debug!(path = %path.display(), beads_dir = %beads_dir.display(), "Validating sync path");

    // CRITICAL: Check for git path access first (hard invariant - NGI-3)
    let git_check = validate_no_git_path(path);
    if !git_check.is_allowed() {
        warn!(
            path = %path.display(),
            reason = %git_check.rejection_reason().unwrap_or_default(),
            "Git path access blocked"
        );
        return git_check;
    }

    let had_parent_dir = path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir));
    let Some(normalized_path) = normalize_path_lexically(path) else {
        let result = PathValidation::TraversalAttempt {
            path: path.to_path_buf(),
        };
        warn!(
            path = %path.display(),
            reason = %result.rejection_reason().unwrap_or_default(),
            "Path validation rejected"
        );
        return result;
    };

    // Canonicalize the beads directory
    let canonical_beads = match dunce::canonicalize(beads_dir) {
        Ok(p) => p,
        Err(e) => {
            let result = PathValidation::CanonicalizationFailed {
                path: beads_dir.to_path_buf(),
                error: e.to_string(),
            };
            warn!(
                path = %beads_dir.display(),
                error = %e,
                "Beads directory canonicalization failed"
            );
            return result;
        }
    };

    if let Some(result) =
        symlink_escape_for_existing_ancestor(&normalized_path, beads_dir, &canonical_beads)
    {
        warn!(
            path = %path.display(),
            reason = %result.rejection_reason().unwrap_or_default(),
            "Path validation rejected"
        );
        return result;
    }

    if had_parent_dir
        && !path_within(&normalized_path, beads_dir)
        && !path_within(&normalized_path, &canonical_beads)
    {
        let result = PathValidation::TraversalAttempt {
            path: path.to_path_buf(),
        };
        warn!(
            path = %path.display(),
            reason = %result.rejection_reason().unwrap_or_default(),
            "Path validation rejected"
        );
        return result;
    }

    // For new files that don't exist yet, we check the parent directory
    let path_to_check = if normalized_path.exists() {
        normalized_path.clone()
    } else {
        // For non-existent files, verify the parent exists and is valid
        match normalized_path.parent() {
            Some(parent) if parent.exists() => parent.to_path_buf(),
            _ => {
                // If parent doesn't exist, just check if the path would be under beads_dir
                if let Ok(relative) = normalized_path.strip_prefix(&canonical_beads) {
                    // Path is specified relative to beads_dir
                    if !relative.to_string_lossy().contains("..") {
                        return validate_extension_and_name(&normalized_path);
                    }
                }
                // Otherwise, try to check as-is
                normalized_path.clone()
            }
        }
    };

    // Canonicalize the path (or its parent for new files)
    let canonical_path = match dunce::canonicalize(&path_to_check) {
        Ok(p) => p,
        Err(e) => {
            // For non-existent files, we can't canonicalize, so check prefix
            if !normalized_path.exists() {
                // Check if the path starts with the beads directory
                if path_within(&normalized_path, beads_dir)
                    || path_within(&normalized_path, &canonical_beads)
                {
                    return validate_extension_and_name(&normalized_path);
                }
            }
            let result = PathValidation::CanonicalizationFailed {
                path: path.to_path_buf(),
                error: e.to_string(),
            };
            warn!(
                path = %path.display(),
                error = %e,
                "Path canonicalization failed"
            );
            return result;
        }
    };

    // Check if the path is a symlink pointing outside beads_dir
    if normalized_path.is_symlink()
        && let Ok(target) = std::fs::read_link(&normalized_path)
    {
        let canonical_target = resolve_symlink_target_for_validation(&normalized_path, &target);
        if !path_within(&canonical_target, &canonical_beads) {
            let result = PathValidation::SymlinkEscape {
                path: path.to_path_buf(),
                target: canonical_target,
            };
            warn!(
                path = %path.display(),
                target = %target.display(),
                "Symlink escape detected"
            );
            return result;
        }
    }

    if normalized_path.exists() {
        match std::fs::symlink_metadata(&normalized_path) {
            Ok(metadata) if !metadata.is_file() => {
                let result = PathValidation::NonRegularFile {
                    path: path.to_path_buf(),
                };
                warn!(
                    path = %path.display(),
                    reason = %result.rejection_reason().unwrap_or_default(),
                    "Path validation rejected"
                );
                return result;
            }
            Ok(_) => {}
            Err(e) => {
                let result = PathValidation::CanonicalizationFailed {
                    path: path.to_path_buf(),
                    error: e.to_string(),
                };
                warn!(
                    path = %path.display(),
                    error = %e,
                    "Path metadata lookup failed"
                );
                return result;
            }
        }
    }

    // Verify the path is under the beads directory
    // For existing files, use the canonical path; for new files, use the parent's canonical + filename
    let effective_canonical = if normalized_path.exists() {
        canonical_path
    } else {
        canonical_path.join(normalized_path.file_name().unwrap_or_default())
    };

    if !path_within(&effective_canonical, &canonical_beads) {
        let result = PathValidation::OutsideBeadsDir {
            path: path.to_path_buf(),
            beads_dir: canonical_beads,
        };
        warn!(
            path = %path.display(),
            beads_dir = %beads_dir.display(),
            reason = %result.rejection_reason().unwrap_or_default(),
            "Path validation rejected"
        );
        return result;
    }

    // Validate extension and name
    let extension_result = validate_extension_and_name(&normalized_path);
    if !extension_result.is_allowed() {
        warn!(
            path = %path.display(),
            reason = %extension_result.rejection_reason().unwrap_or_default(),
            "Path validation rejected"
        );
        return extension_result;
    }

    debug!(path = %path.display(), "Path validated for sync I/O");
    PathValidation::Allowed
}

/// Validates that the file extension or name is in the allowlist.
fn validate_extension_and_name(path: &Path) -> PathValidation {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    // Check exact name matches first
    if ALLOWED_EXACT_NAMES.iter().any(|&name| file_name == name) {
        return PathValidation::Allowed;
    }

    if is_allowed_jsonl_temp_name(&file_name) {
        return PathValidation::Allowed;
    }

    // Check extension matches
    // Handle compound extensions like .jsonl.tmp
    for allowed_ext in ALLOWED_EXTENSIONS {
        if file_name.ends_with(&format!(".{allowed_ext}")) {
            return PathValidation::Allowed;
        }
    }

    // Extract simple extension for error message
    let extension = path
        .extension()
        .map_or_else(|| "none".to_string(), |e| e.to_string_lossy().to_string());

    PathValidation::DisallowedExtension {
        path: path.to_path_buf(),
        extension,
    }
}

fn is_allowed_jsonl_temp_name(file_name: &str) -> bool {
    if file_name.ends_with(".jsonl.tmp") {
        return true;
    }

    if let Some((base, suffix)) = file_name.rsplit_once(".jsonl")
        && !base.is_empty()
        && is_jsonl_staging_suffix(suffix)
    {
        return true;
    }

    let Some(prefix) = file_name.strip_suffix(".tmp") else {
        return false;
    };
    let Some((base, pid)) = prefix.rsplit_once(".jsonl.") else {
        return false;
    };

    !base.is_empty() && !pid.is_empty() && pid.chars().all(|c| c.is_ascii_digit())
}

/// Recognizes the disposable staging suffix appended to an exact target leaf.
///
/// Cleanup callers must first match the complete target name without lossy
/// conversion. A valid suffix alone never authorizes removal of a file.
#[must_use]
pub(super) fn is_jsonl_staging_suffix(suffix: &str) -> bool {
    let Some(fields) = suffix
        .strip_prefix(".br-stage.")
        .and_then(|value| value.strip_suffix(".tmp"))
    else {
        return false;
    };
    let Some((pid, attempt)) = fields.split_once('.') else {
        return false;
    };
    let canonical_u32 = |value: &str| {
        !value.is_empty()
            && (value.len() == 1 || !value.starts_with('0'))
            && value.bytes().all(|byte| byte.is_ascii_digit())
            && value.parse::<u32>().is_ok()
    };

    canonical_u32(pid) && pid != "0" && canonical_u32(attempt)
}

/// Validates a path and returns an error if it's not allowed.
///
/// This is a convenience wrapper around `validate_sync_path` that returns
/// a `Result` for easier use in sync functions.
///
/// # Errors
///
/// Returns `BeadsError::Config` with a descriptive message if the path is not allowed.
pub fn require_valid_sync_path(path: &Path, beads_dir: &Path) -> Result<()> {
    let validation = validate_sync_path(path, beads_dir);
    match validation {
        PathValidation::Allowed => Ok(()),
        _ => Err(BeadsError::Config(
            validation
                .rejection_reason()
                .unwrap_or_else(|| "Path validation failed".to_string()),
        )),
    }
}

/// Checks if a path would be allowed for sync without logging.
///
/// This is useful for preflight checks where we want to validate paths
/// before attempting operations.
#[must_use]
pub fn is_sync_path_allowed(path: &Path, beads_dir: &Path) -> bool {
    let Some(normalized_path) = normalize_path_lexically(path) else {
        return false;
    };

    validate_sync_path(&normalized_path, beads_dir).is_allowed()
}

/// Validates a path for sync operations with optional external path support.
///
/// This is the main entry point for sync path validation. It enforces:
/// 1. Git paths are ALWAYS rejected (hard invariant)
/// 2. Paths outside `.beads/` require explicit `allow_external` opt-in
/// 3. External paths must still be valid JSONL files (not arbitrary files)
///
/// # Arguments
///
/// * `path` - The path to validate
/// * `beads_dir` - The `.beads` directory path
/// * `allow_external` - Whether to allow paths outside `.beads/`
///
/// # Errors
///
/// Returns `BeadsError::Config` with a descriptive message if validation fails.
///
/// # Examples
///
/// ```ignore
/// // Normal case: path inside .beads/
/// validate_sync_path_with_external(&path, &beads_dir, false)?;
///
/// // External JSONL with opt-in
/// validate_sync_path_with_external(&external_jsonl, &beads_dir, true)?;
/// ```
pub fn validate_sync_path_with_external(
    path: &Path,
    beads_dir: &Path,
    allow_external: bool,
) -> Result<()> {
    // If a path still points at `.beads/`, keep the stricter internal
    // allowlist and symlink-escape checks even when external JSONL is enabled.
    let canonical_beads =
        dunce::canonicalize(beads_dir).unwrap_or_else(|_| beads_dir.to_path_buf());
    let resolved_path = if path.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    // A dotdot-carrying path that physically resolves inside `.beads/`
    // (e.g. `--db root/x/../.beads/beads.db`) must classify as internal:
    // the raw form never prefix-matches the canonicalized beads_dir, and
    // misclassifying it external refused valid workspaces (#409 routing
    // cluster). Lexical normalization only widens into the *stricter*
    // internal branch, whose validate_sync_path re-normalizes and runs the
    // symlink-escape checks itself.
    let normalized_resolved = normalize_path_lexically(&resolved_path);
    // The final disjunct resolves both operands to the shared comparison
    // spelling: on Windows a verbatim (`\\?\`) or 8.3-aliased descendant of a
    // plain `.beads` still classifies internal instead of being refused as
    // external (#413). Like the lexical widening above, this only routes into
    // the *stricter* internal branch, which re-validates the path itself.
    let is_internal = path_within(path, beads_dir)
        || path_within(path, &canonical_beads)
        || path_within(&resolved_path, beads_dir)
        || path_within(&resolved_path, &canonical_beads)
        || normalized_resolved.as_deref().is_some_and(|normalized| {
            path_within(normalized, beads_dir) || path_within(normalized, &canonical_beads)
        })
        || authority_path_within(&resolved_path, beads_dir);

    // CRITICAL: Git paths are ALWAYS rejected, even with allow_external. Do
    // not disclose an absolute external path while reporting that rejection.
    let git_check = validate_no_git_path(path);
    if !git_check.is_allowed() {
        let reason = if is_internal {
            git_check
                .rejection_reason()
                .unwrap_or_else(|| "Git path access denied".to_string())
        } else {
            format!(
                "{} targets git internals; sync never accesses .git/",
                external_path_descriptor(path)
            )
        };
        return Err(BeadsError::Config(reason));
    }

    if is_internal {
        return require_valid_sync_path(path, beads_dir);
    }

    // If external paths are allowed, only validate file type (not containment).
    if allow_external {
        let path_sha256 = external_path_sha256(path);
        tracing::info!(
            path = "<external-source>",
            path_sha256,
            "Using external JSONL path (--allow-external-jsonl)"
        );
        return validate_external_jsonl_path(path);
    }

    Err(BeadsError::Config(format!(
        "{} is outside .beads; pass --allow-external-jsonl to authorize it",
        external_path_descriptor(path)
    )))
}

fn validate_external_jsonl_path(path: &Path) -> Result<()> {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    // Case-sensitive check is intentional: JSONL files should use lowercase .jsonl extension
    #[allow(clippy::case_sensitive_file_extension_comparisons)]
    if !file_name.ends_with(".jsonl") && !is_allowed_jsonl_temp_name(&file_name) {
        return Err(BeadsError::Config(format!(
            "{} must be a .jsonl file",
            external_path_descriptor(path)
        )));
    }

    for component in path.components() {
        if matches!(component, std::path::Component::ParentDir) {
            return Err(BeadsError::Config(format!(
                "{} contains traversal sequences",
                external_path_descriptor(path)
            )));
        }
    }

    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() {
            return Err(BeadsError::Config(format!(
                "{} must not be a symlink",
                external_path_descriptor(path)
            )));
        }
        if !metadata.is_file() {
            return Err(BeadsError::Config(format!(
                "{} must be a regular file",
                external_path_descriptor(path)
            )));
        }
    }

    Ok(())
}

/// Require that a path is safe for destructive sync operations (delete/overwrite).
///
/// This guard enforces the sync allowlist and ensures we never delete or overwrite
/// files outside `.beads/`, except for explicitly allowed external JSONL paths.
///
/// # Errors
///
/// Returns `BeadsError::Config` if the path is unsafe. Rejections are logged with
/// the attempted operation for auditability.
pub fn require_safe_sync_overwrite_path(
    path: &Path,
    beads_dir: &Path,
    allow_external: bool,
    operation: &str,
) -> Result<()> {
    let canonical_beads =
        dunce::canonicalize(beads_dir).unwrap_or_else(|_| beads_dir.to_path_buf());

    // Resolve relative paths against cwd so that `.beads/issues.jsonl.<pid>.tmp`
    // is correctly recognized as internal when beads_dir is absolute (#238).
    let resolved_path = if path.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    // As in `validate_sync_path_with_external`, the shared-spelling disjunct
    // keeps Windows verbatim/8.3 descendants of a plain `.beads` in the
    // stricter internal branch instead of refusing them as external (#413).
    let is_internal = path_within(&resolved_path, beads_dir)
        || path_within(&resolved_path, &canonical_beads)
        || path_within(path, beads_dir)
        || path_within(path, &canonical_beads)
        || authority_path_within(&resolved_path, beads_dir);

    if is_internal {
        let validation = validate_sync_path(path, beads_dir);
        if validation.is_allowed() {
            debug!(
                path = %path.display(),
                operation,
                "Sync path approved for destructive operation"
            );
            return Ok(());
        }

        let reason = validation
            .rejection_reason()
            .unwrap_or_else(|| "Path validation failed".to_string());
        warn!(
            path = %path.display(),
            operation,
            reason = %reason,
            "Sync destructive path rejected"
        );
        return Err(BeadsError::Config(reason));
    }

    let path_sha256 = external_path_sha256(path);
    if !allow_external {
        let reason = format!(
            "Refusing to {operation} outside .beads: {}",
            external_path_descriptor(path)
        );
        warn!(
            path = "<external-path>",
            path_sha256,
            operation,
            reason = %reason,
            "Sync destructive path rejected"
        );
        return Err(BeadsError::Config(reason));
    }

    match validate_sync_path_with_external(path, beads_dir, true) {
        Ok(()) => {
            debug!(
                path = "<external-path>",
                path_sha256, operation, "External sync path approved for destructive operation"
            );
            Ok(())
        }
        Err(err) => {
            warn!(
                path = "<external-path>",
                path_sha256,
                operation,
                error = %err,
                "Sync destructive path rejected"
            );
            Err(err)
        }
    }
}

/// Validates a temp file path for atomic write operations.
///
/// Temp files must:
/// 1. Be in the same directory as the target file (for atomic rename)
/// 2. Not target git internals
/// 3. Have the `.tmp` extension
///
/// # Errors
///
/// Returns `BeadsError::Config` if validation fails.
pub fn validate_temp_file_path(
    temp_path: &Path,
    target_path: &Path,
    beads_dir: &Path,
    allow_external: bool,
) -> Result<()> {
    let canonical_beads =
        dunce::canonicalize(beads_dir).unwrap_or_else(|_| beads_dir.to_path_buf());
    let temp_is_external =
        !path_within(temp_path, beads_dir) && !path_within(temp_path, &canonical_beads);
    let safe_temp = if temp_is_external {
        external_path_descriptor(temp_path)
    } else {
        temp_path.display().to_string()
    };
    let target_is_external =
        !path_within(target_path, beads_dir) && !path_within(target_path, &canonical_beads);
    let safe_target = if target_is_external {
        external_path_descriptor(target_path)
    } else {
        target_path.display().to_string()
    };

    // Git check is always enforced
    let git_check = validate_no_git_path(temp_path);
    if !git_check.is_allowed() {
        let reason = if temp_is_external {
            format!("{safe_temp} targets git internals; sync never accesses .git/")
        } else {
            git_check
                .rejection_reason()
                .unwrap_or_else(|| "Git path access denied".to_string())
        };
        return Err(BeadsError::Config(reason));
    }

    // Verify temp file is in the same directory as target (PC-4)
    let temp_parent = temp_path.parent();
    let target_parent = target_path.parent();

    if temp_parent != target_parent {
        return Err(BeadsError::Config(format!(
            "Temp file '{}' must be in the same directory as target '{}' (safety invariant PC-4)",
            safe_temp, safe_target
        )));
    }

    let has_tmp_extension = temp_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tmp"));
    if !has_tmp_extension {
        return Err(BeadsError::Config(format!(
            "Temp file '{}' must use a .tmp extension",
            safe_temp
        )));
    }

    validate_sync_path_with_external(temp_path, beads_dir, allow_external)
}

#[cfg(any(unix, windows))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonlFileIdentity {
    device_id: u64,
    inode: u64,
}

#[cfg(any(unix, windows))]
impl JsonlFileIdentity {
    /// Returns the filesystem device containing the opened file.
    #[must_use]
    pub const fn device_id(self) -> u64 {
        self.device_id
    }

    /// Returns the inode number of the opened file.
    #[must_use]
    pub const fn inode(self) -> u64 {
        self.inode
    }

    /// Returns the Windows volume serial number containing the opened file.
    #[cfg(windows)]
    #[must_use]
    pub const fn volume_serial_number(self) -> u64 {
        self.device_id
    }

    /// Returns the stable Windows file index observed from the opened handle.
    #[cfg(windows)]
    #[must_use]
    pub const fn file_index(self) -> u64 {
        self.inode
    }
}

/// A retained capability for one securely traversed JSONL parent directory.
///
/// Publication code can derive sibling names from this handle without
/// re-resolving the parent through the process working directory.
#[cfg(any(unix, windows))]
#[derive(Debug)]
pub(crate) struct PinnedJsonlParent {
    directory: File,
    canonical_path: PathBuf,
    identity: JsonlFileIdentity,
}

/// Non-Unix builds retain the type-level API but fail closed before a pinned
/// filesystem capability can be constructed.
#[cfg(not(any(unix, windows)))]
#[derive(Debug)]
pub(crate) struct PinnedJsonlParent {
    canonical_path: PathBuf,
}

/// One exact, single-component name interpreted relative to a pinned JSONL
/// parent directory.
#[derive(Debug, Clone)]
pub(crate) struct PinnedJsonlName {
    parent: std::sync::Arc<PinnedJsonlParent>,
    leaf: std::ffi::OsString,
    display_path: PathBuf,
}

fn validate_pinned_jsonl_leaf(leaf: &OsStr) -> Result<()> {
    let leaf_digest = raw_os_str_sha256(leaf);
    let mut components = Path::new(leaf).components();
    let is_exact_normal_component = matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(component)), None) if component == leaf
    );
    if !is_exact_normal_component {
        return Err(BeadsError::Config(format!(
            "JSONL leaf <leaf sha256={leaf_digest}> must be exactly one normal filesystem component"
        )));
    }

    #[cfg(unix)]
    let contains_nul = {
        use std::os::unix::ffi::OsStrExt;
        leaf.as_bytes().contains(&0)
    };
    #[cfg(windows)]
    let contains_nul = {
        use std::os::windows::ffi::OsStrExt;
        leaf.encode_wide().any(|unit| unit == 0)
    };
    #[cfg(not(any(unix, windows)))]
    let contains_nul = leaf.to_string_lossy().contains('\0');
    if contains_nul {
        return Err(BeadsError::Config(format!(
            "JSONL leaf <leaf sha256={leaf_digest}> contains an embedded NUL"
        )));
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        if leaf.encode_wide().any(|unit| unit == u16::from(b':')) {
            return Err(BeadsError::Config(format!(
                "JSONL leaf <leaf sha256={leaf_digest}> contains a Windows alternate-data-stream separator"
            )));
        }
    }

    Ok(())
}

impl PinnedJsonlName {
    /// Creates an optional directory relative to the retained parent. The
    /// caller must pin the resulting directory before opening any children.
    pub(super) fn create_directory_if_absent(&self) -> Result<()> {
        self.parent.verify_route()?;
        #[cfg(unix)]
        let result = rustix::fs::mkdirat(self.parent.as_file(), &self.leaf, rustix::fs::Mode::RWXU)
            .map_err(std::io::Error::from);
        #[cfg(windows)]
        let result = cap_primitives::fs::create_dir(
            self.parent.as_file(),
            Path::new(&self.leaf),
            &cap_primitives::fs::DirOptions::new(),
        );
        #[cfg(not(any(unix, windows)))]
        let result = Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "pinned directories are unavailable on this platform",
        ));
        match result {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        self.parent.verify_route()
    }

    /// Enumerates names through the retained directory, never its mutable path.
    pub(super) fn sibling_names(&self) -> Result<Vec<OsString>> {
        self.parent.verify_route()?;
        #[cfg(unix)]
        let names = {
            use std::os::unix::ffi::OsStrExt;

            rustix::fs::Dir::read_from(self.parent.as_file())
                .map_err(|error| BeadsError::Io(error.into()))?
                .map(|entry| {
                    entry
                        .map(|entry| OsStr::from_bytes(entry.file_name().to_bytes()).to_os_string())
                        .map_err(|error| BeadsError::Io(error.into()))
                })
                .collect::<Result<Vec<_>>>()?
        };
        #[cfg(windows)]
        let names = cap_primitives::fs::read_dir(self.parent.as_file(), Path::new("."))?
            .map(|entry| entry.map(|entry| entry.file_name()).map_err(BeadsError::Io))
            .collect::<Result<Vec<_>>>()?;
        #[cfg(not(any(unix, windows)))]
        let names = Vec::new();
        self.parent.verify_route()?;
        Ok(names)
    }

    /// Opens a lock probe without following a leaf symlink. Windows probes
    /// share deletion so a waiter's delete-on-close handle can remain live.
    pub(super) fn open_optional_lock_registration(&self) -> Result<Option<OpenedJsonlSource>> {
        #[cfg(unix)]
        let opened = match self.open_relative_regular_once()? {
            Some(file) => {
                let identity =
                    jsonl_file_identity(&regular_jsonl_fd_metadata(&file, &self.display_path)?);
                Some(OpenedJsonlSource { file, identity })
            }
            None => None,
        };
        #[cfg(windows)]
        let opened = {
            let share_mode = Self::FILE_SHARE_READ | Self::FILE_SHARE_WRITE | 0x0000_0004;
            match self.open_relative_regular_once_with_share_mode(share_mode)? {
                Some(file) => {
                    let identity = windows_jsonl_file_identity(&file, &self.display_path)?;
                    Some(OpenedJsonlSource { file, identity })
                }
                None => None,
            }
        };
        #[cfg(not(any(unix, windows)))]
        let opened = None;
        Ok(opened)
    }

    /// Allocates a new waiter through the pinned directory. Windows ties
    /// cleanup to this handle, rather than deleting a potentially replaced path.
    pub(super) fn create_lock_registration_if_absent(&self) -> Result<Option<OpenedJsonlSource>> {
        self.parent.verify_route()?;
        #[cfg(unix)]
        let opened = match self.create_new_regular_if_absent()? {
            Some(file) => {
                let identity =
                    jsonl_file_identity(&regular_jsonl_fd_metadata(&file, &self.display_path)?);
                Some(OpenedJsonlSource { file, identity })
            }
            None => None,
        };
        #[cfg(windows)]
        let opened = {
            use cap_primitives::fs::{FollowSymlinks, OpenOptions, OpenOptionsExt, open};
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_DELETE_ON_CLOSE, FILE_SHARE_DELETE,
            };

            let share_mode = Self::FILE_SHARE_READ | Self::FILE_SHARE_WRITE | FILE_SHARE_DELETE;
            let mut options = OpenOptions::new();
            options.read(true).write(true).create_new(true);
            options._cap_fs_ext_follow(FollowSymlinks::No);
            options
                .share_mode(share_mode)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
            match open(self.parent.as_file(), Path::new(&self.leaf), &options) {
                Ok(file) => {
                    regular_jsonl_fd_metadata(&file, &self.display_path)?;
                    let identity = windows_jsonl_file_identity(&file, &self.display_path)?;
                    self.verify_relative_identity_with_share_mode(identity, share_mode)?;
                    Some(OpenedJsonlSource { file, identity })
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(error) => return Err(error.into()),
            }
        };
        #[cfg(not(any(unix, windows)))]
        let opened = None;
        self.parent.verify_route()?;
        Ok(opened)
    }

    /// Returns the retained parent-directory capability.
    #[must_use]
    pub(crate) fn parent(&self) -> &PinnedJsonlParent {
        &self.parent
    }

    /// Returns the exact, non-lossy leaf interpreted relative to `parent()`.
    #[must_use]
    pub(crate) fn leaf(&self) -> &OsStr {
        &self.leaf
    }

    /// Returns the diagnostic path captured when this name was constructed.
    ///
    /// Filesystem operations must use `parent()` and `leaf()`, not this path.
    #[must_use]
    pub(crate) fn display_path(&self) -> &Path {
        &self.display_path
    }

    /// Returns a digest of the raw platform representation of the leaf.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn leaf_sha256(&self) -> String {
        raw_os_str_sha256(&self.leaf)
    }

    /// Derives another exact sibling name under the same retained parent.
    pub(crate) fn with_leaf(&self, leaf: &OsStr) -> Result<Self> {
        validate_pinned_jsonl_leaf(leaf)?;
        Ok(Self {
            parent: std::sync::Arc::clone(&self.parent),
            leaf: leaf.to_os_string(),
            display_path: self.parent.canonical_path().join(leaf),
        })
    }

    /// Resolves one sibling path against the retained parent without
    /// re-traversing that parent through the process namespace.
    pub(crate) fn with_sibling_path(&self, path: &Path) -> Result<Self> {
        #[cfg(any(unix, windows))]
        let absolute = absolute_jsonl_source_path(path)?;
        #[cfg(not(any(unix, windows)))]
        let absolute = path.to_path_buf();
        let parent = absolute.parent().ok_or_else(|| {
            BeadsError::Config(format!(
                "JSONL sibling {} has no parent directory",
                external_path_descriptor(path)
            ))
        })?;
        // The retained parent route is a lexical spelling; a sibling may
        // arrive as a canonical (Windows verbatim or 8.3-resolved) spelling of
        // the same directory. Compare through the shared convention so one
        // directory always matches itself, while a genuinely different parent
        // still refuses the capability (#413).
        if !authority_paths_equivalent(parent, self.parent.canonical_path()) {
            return Err(BeadsError::SyncConflict {
                message:
                    "JSONL sibling path does not belong to the retained parent-directory capability"
                        .to_string(),
            });
        }
        let leaf = absolute.file_name().ok_or_else(|| {
            BeadsError::Config(format!(
                "JSONL sibling {} has no leaf name",
                external_path_descriptor(path)
            ))
        })?;
        self.with_leaf(leaf)
    }
}

/// Open flags for the retained directory capability at the end of a stable
/// route: a real read handle, because callers `fstat`, `fsync`, and `openat`
/// through it.
#[cfg(unix)]
const STABLE_ROUTE_DIRECTORY_FLAGS: rustix::fs::OFlags = rustix::fs::OFlags::RDONLY
    .union(rustix::fs::OFlags::DIRECTORY)
    .union(rustix::fs::OFlags::NOFOLLOW)
    .union(rustix::fs::OFlags::CLOEXEC)
    .union(rustix::fs::OFlags::NONBLOCK);

/// Open flags for the intermediate components of a stable route (the
/// filesystem root and every ancestor above the pinned directory).
///
/// These handles exist only to anchor the next `openat` step, so on Linux they
/// are `O_PATH` handles: the kernel resolves them without granting read access
/// and without consulting LSM `file_open` hooks, which keeps the traversal
/// working under Landlock-style sandboxes that deny `READ_DIR` on `/` (#436).
/// `O_PATH | O_DIRECTORY | O_NOFOLLOW` still fails with `ENOTDIR` on a symlink
/// or non-directory component, so the no-symlink traversal guarantee is kept.
/// Other Unix targets have no `O_PATH`, so they keep using read handles.
#[cfg(any(target_os = "linux", target_os = "android"))]
const STABLE_ROUTE_TRAVERSAL_FLAGS: rustix::fs::OFlags = rustix::fs::OFlags::PATH
    .union(rustix::fs::OFlags::DIRECTORY)
    .union(rustix::fs::OFlags::NOFOLLOW)
    .union(rustix::fs::OFlags::CLOEXEC);

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
const STABLE_ROUTE_TRAVERSAL_FLAGS: rustix::fs::OFlags = STABLE_ROUTE_DIRECTORY_FLAGS;

#[cfg(unix)]
fn open_jsonl_directory_via_stable_route(
    display_path: &Path,
    absolute_directory: &Path,
) -> Result<File> {
    use rustix::fs::{CWD, Mode, openat};
    use rustix::io::Errno;

    let descriptor = external_path_descriptor(display_path);
    let mut components = absolute_directory.components();
    if !matches!(components.next(), Some(std::path::Component::RootDir)) {
        return Err(BeadsError::Config(format!(
            "Could not anchor JSONL parent {descriptor} at the filesystem root"
        )));
    }
    let mut names = Vec::new();
    for component in components {
        let std::path::Component::Normal(name) = component else {
            return Err(BeadsError::Config(format!(
                "JSONL parent {descriptor} contains an unsupported filesystem route component"
            )));
        };
        names.push(name);
    }

    // Only the final component becomes the retained capability; the root and
    // every ancestor are traversal-only anchors.
    let root_flags = if names.is_empty() {
        STABLE_ROUTE_DIRECTORY_FLAGS
    } else {
        STABLE_ROUTE_TRAVERSAL_FLAGS
    };
    let mut route = openat(CWD, "/", root_flags, Mode::empty()).map_err(|error| {
        BeadsError::Config(format!(
            "Could not open the filesystem root while pinning JSONL parent {descriptor}: {error}"
        ))
    })?;
    let last_index = names.len().saturating_sub(1);
    for (index, name) in names.iter().copied().enumerate() {
        let flags = if index == last_index {
            STABLE_ROUTE_DIRECTORY_FLAGS
        } else {
            STABLE_ROUTE_TRAVERSAL_FLAGS
        };
        route = match openat(&route, name, flags, Mode::empty()) {
            Ok(next) => next,
            Err(error) if error == Errno::LOOP || error == Errno::NOTDIR => {
                return Err(BeadsError::Config(format!(
                    "JSONL parent component for {descriptor} must not be a symlink and must be a directory"
                )));
            }
            Err(error) => {
                return Err(BeadsError::Config(format!(
                    "Could not securely traverse JSONL parent {descriptor}: {error}"
                )));
            }
        };
    }

    let directory = File::from(route);
    let metadata = directory.metadata().map_err(|error| {
        BeadsError::Config(format!(
            "Could not inspect pinned JSONL parent {descriptor}: {error}"
        ))
    })?;
    if !metadata.is_dir() {
        return Err(BeadsError::Config(format!(
            "Pinned JSONL parent {descriptor} is not a directory"
        )));
    }
    Ok(directory)
}

#[cfg(windows)]
fn open_jsonl_directory_via_stable_route(
    display_path: &Path,
    absolute_directory: &Path,
) -> Result<File> {
    use cap_primitives::ambient_authority;
    use cap_primitives::fs::{open_ambient_dir, open_dir_nofollow};

    let descriptor = external_path_descriptor(display_path);
    let mut components = absolute_directory.components();
    let Some(std::path::Component::Prefix(prefix)) = components.next() else {
        return Err(BeadsError::Config(format!(
            "Could not anchor JSONL parent {descriptor} at a Windows volume root"
        )));
    };
    let mut volume_root = PathBuf::from(prefix.as_os_str());
    if !matches!(components.next(), Some(std::path::Component::RootDir)) {
        return Err(BeadsError::Config(format!(
            "Could not anchor JSONL parent {descriptor} at a Windows volume root"
        )));
    }
    volume_root.push(std::path::Component::RootDir.as_os_str());

    // cap-primitives opens directory handles without FILE_SHARE_DELETE on
    // Windows. Retaining the final handle therefore prevents its namespace
    // entry from being renamed or deleted underneath capability-relative
    // operations.
    let mut route =
        open_ambient_dir(&volume_root, ambient_authority()).map_err(|error| {
            BeadsError::Config(format!(
                "Could not open the Windows volume root while pinning JSONL parent {descriptor}: {error}"
            ))
        })?;
    for component in components {
        let std::path::Component::Normal(name) = component else {
            return Err(BeadsError::Config(format!(
                "JSONL parent {descriptor} contains an unsupported filesystem route component"
            )));
        };
        route = open_dir_nofollow(&route, Path::new(name)).map_err(|error| {
            BeadsError::Config(format!(
                "JSONL parent component for {descriptor} must be a non-reparse directory: {error}"
            ))
        })?;
    }

    let metadata = route.metadata().map_err(|error| {
        BeadsError::Config(format!(
            "Could not inspect pinned JSONL parent {descriptor}: {error}"
        ))
    })?;
    if !metadata.is_dir() {
        return Err(BeadsError::Config(format!(
            "Pinned JSONL parent {descriptor} is not a directory"
        )));
    }
    Ok(route)
}

#[cfg(unix)]
impl PinnedJsonlParent {
    /// Returns the lexically normalized absolute route used to acquire this fd.
    #[must_use]
    pub(crate) fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    /// Returns the device/inode identity of the retained directory fd.
    #[must_use]
    pub(crate) const fn identity(&self) -> JsonlFileIdentity {
        self.identity
    }

    /// Borrows the retained directory fd for handle-relative syscalls.
    #[must_use]
    pub(crate) const fn as_file(&self) -> &File {
        &self.directory
    }

    /// Reopens the original route securely and checks that it still names the
    /// retained directory.
    pub(crate) fn verify_route(&self) -> Result<()> {
        let reopened =
            open_jsonl_directory_via_stable_route(&self.canonical_path, &self.canonical_path)
                .map_err(|error| BeadsError::SyncConflict {
                    message: format!(
                        "JSONL parent route could not be re-witnessed after its directory capability was pinned: {error}"
                    ),
                })?;
        let observed = jsonl_file_identity(&reopened.metadata().map_err(|error| {
            BeadsError::Config(format!(
                "Could not re-witness pinned JSONL parent {}: {error}",
                external_path_descriptor(&self.canonical_path)
            ))
        })?);
        if observed != self.identity {
            return Err(BeadsError::SyncConflict {
                message: "JSONL parent route changed after its directory capability was pinned"
                    .to_string(),
            });
        }
        Ok(())
    }

    /// Makes namespace changes performed through this retained directory fd
    /// durable.
    pub(crate) fn fsync(&self) -> std::io::Result<()> {
        rustix::fs::fsync(&self.directory).map_err(std::io::Error::from)
    }
}

#[cfg(windows)]
impl PinnedJsonlParent {
    /// Returns the lexically normalized absolute route used to acquire this
    /// retained Windows directory handle.
    #[must_use]
    pub(crate) fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    /// Returns the volume/file-index identity of the retained directory.
    #[must_use]
    pub(crate) const fn identity(&self) -> JsonlFileIdentity {
        self.identity
    }

    /// Borrows the retained directory handle for capability-relative calls.
    #[must_use]
    pub(crate) const fn as_file(&self) -> &File {
        &self.directory
    }

    /// Reopens the original no-follow route and checks that it still names the
    /// retained directory handle.
    pub(crate) fn verify_route(&self) -> Result<()> {
        let reopened =
            open_jsonl_directory_via_stable_route(&self.canonical_path, &self.canonical_path)
                .map_err(|error| BeadsError::SyncConflict {
                    message: format!(
                        "JSONL parent route could not be re-witnessed after its Windows directory capability was pinned: {error}"
                    ),
                })?;
        let observed =
            windows_jsonl_file_identity(&reopened, &self.canonical_path).map_err(|error| {
                BeadsError::SyncConflict {
                    message: format!(
                        "Could not re-witness pinned Windows JSONL parent identity: {error}"
                    ),
                }
            })?;
        if observed != self.identity {
            return Err(BeadsError::SyncConflict {
                message:
                    "JSONL parent route changed after its Windows directory capability was pinned"
                        .to_string(),
            });
        }
        Ok(())
    }

    /// Windows has no documented unprivileged equivalent of directory fsync.
    ///
    /// Returning success here would falsely certify namespace durability.
    pub(crate) fn fsync(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Windows cannot certify directory-entry durability: FlushFileBuffers requires a writable file handle and ReplaceFileW write-through is unsupported",
        ))
    }
}

#[cfg(not(any(unix, windows)))]
impl PinnedJsonlParent {
    #[must_use]
    pub(crate) fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    pub(crate) fn verify_route(&self) -> Result<()> {
        Err(BeadsError::Config(
            "Pinned JSONL parent handles are unavailable on this platform".to_string(),
        ))
    }

    pub(crate) fn fsync(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "pinned JSONL parent handles are unavailable on this platform",
        ))
    }
}

#[cfg(unix)]
impl PinnedJsonlName {
    fn open_relative_regular_once(&self) -> Result<Option<File>> {
        use rustix::fs::{Mode, OFlags, openat};
        use rustix::io::Errno;

        let leaf_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let descriptor = external_path_descriptor(&self.display_path);
        let opened = match openat(self.parent.as_file(), &self.leaf, leaf_flags, Mode::empty()) {
            Ok(opened) => opened,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => {
                return Err(BeadsError::Config(format!(
                    "JSONL leaf for {descriptor} must not be a symlink"
                )));
            }
            Err(error) => {
                return Err(BeadsError::Config(format!(
                    "Could not open pinned JSONL leaf {descriptor}: {error}"
                )));
            }
        };
        let file = File::from(opened);
        regular_jsonl_fd_metadata(&file, &self.display_path)?;
        Ok(Some(file))
    }

    fn verify_relative_identity(&self, expected: JsonlFileIdentity) -> Result<()> {
        let Some(observed) = self.open_relative_regular_once()? else {
            return Err(BeadsError::SyncConflict {
                message: "Pinned JSONL leaf disappeared during identity verification".to_string(),
            });
        };
        let observed = jsonl_file_identity(&observed.metadata().map_err(|error| {
            BeadsError::Config(format!(
                "Could not inspect pinned JSONL leaf {}: {error}",
                external_path_descriptor(&self.display_path)
            ))
        })?);
        if observed != expected {
            return Err(BeadsError::SyncConflict {
                message: "Pinned JSONL leaf changed between secure open and identity verification"
                    .to_string(),
            });
        }
        Ok(())
    }

    /// Opens an optional regular leaf relative to the retained parent fd.
    ///
    /// The leaf is reopened after the initial fd validation so a replacement
    /// between `openat` and identity verification is detected.
    pub(crate) fn open_optional_regular(&self) -> Result<Option<OpenedJsonlSource>> {
        let Some(file) = self.open_relative_regular_once()? else {
            return Ok(None);
        };
        let identity = jsonl_file_identity(&file.metadata().map_err(|error| {
            BeadsError::Config(format!(
                "Could not inspect pinned JSONL leaf {}: {error}",
                external_path_descriptor(&self.display_path)
            ))
        })?);
        self.verify_relative_identity(identity)?;
        Ok(Some(OpenedJsonlSource { file, identity }))
    }

    /// Creates a new read/write regular file relative to the retained parent
    /// fd, requesting owner-only `0600` permissions.
    ///
    /// `Ok(None)` means that the exact sibling name already exists. Callers
    /// with a bounded allocator may then try their next prevalidated leaf.
    pub(crate) fn create_new_regular_if_absent(&self) -> Result<Option<File>> {
        use rustix::fs::{Mode, OFlags, openat};
        use rustix::io::Errno;
        use std::os::unix::fs::PermissionsExt;

        let descriptor = external_path_descriptor(&self.display_path);
        let flags = OFlags::RDWR
            | OFlags::CREATE
            | OFlags::EXCL
            | OFlags::NOFOLLOW
            | OFlags::CLOEXEC
            | OFlags::NONBLOCK;
        let opened = openat(
            self.parent.as_file(),
            &self.leaf,
            flags,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|error| match error {
            Errno::LOOP => BeadsError::Config(format!(
                "Pinned JSONL leaf for {descriptor} must not be a symlink"
            )),
            other => BeadsError::Io(std::io::Error::from(other)),
        });
        let opened = match opened {
            Ok(opened) => opened,
            Err(BeadsError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let file = File::from(opened);
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(BeadsError::Io)?;
        let identity = jsonl_file_identity(&regular_jsonl_fd_metadata(&file, &self.display_path)?);
        self.verify_relative_identity(identity)?;
        Ok(Some(file))
    }

    /// Creates a new regular sibling and fails if its exact name exists.
    #[cfg(test)]
    pub(crate) fn create_new_regular(&self) -> Result<File> {
        self.create_new_regular_if_absent()?.ok_or_else(|| {
            BeadsError::Config(format!(
                "Pinned JSONL leaf already exists: {}",
                external_path_descriptor(&self.display_path)
            ))
        })
    }

    /// Removes only the exact regular-file generation identified by
    /// `expected`.
    ///
    /// This is deliberately narrower than a general cleanup primitive. It is
    /// used for verified disposable publication probes and after an atomic
    /// exchange has moved a verified displaced generation to a staging leaf.
    pub(crate) fn remove_regular_if_identity(&self, expected: JsonlFileIdentity) -> Result<()> {
        use rustix::fs::{AtFlags, unlinkat};

        self.parent.verify_route()?;
        let opened = self
            .open_optional_regular()?
            .ok_or_else(|| BeadsError::SyncConflict {
                message: "Verified displaced JSONL recovery leaf disappeared before exact cleanup"
                    .to_string(),
            })?;
        if opened.identity() != expected {
            return Err(BeadsError::SyncConflict {
                message:
                    "Displaced JSONL recovery leaf changed before exact handle-relative cleanup"
                        .to_string(),
            });
        }
        self.verify_relative_identity(expected)?;
        unlinkat(self.parent.as_file(), &self.leaf, AtFlags::empty())
            .map_err(|error| BeadsError::Io(std::io::Error::from(error)))?;
        if self.open_optional_regular()?.is_some() {
            return Err(BeadsError::SyncConflict {
                message:
                    "Displaced JSONL recovery leaf reappeared after exact handle-relative cleanup"
                        .to_string(),
            });
        }
        self.parent.verify_route()?;
        Ok(())
    }

    /// Captures the exact current generation of this pinned leaf, if present.
    pub(crate) fn capture_optional(&self) -> Result<Option<JsonlSourceSnapshot>> {
        self.open_optional_regular()?
            .map(|opened| {
                capture_opened_jsonl_source_snapshot_with_verifier(
                    &self.display_path,
                    opened,
                    None,
                    |identity| self.verify_relative_identity(identity),
                )
            })
            .transpose()
    }

    /// Captures the exact current generation of this pinned leaf.
    pub(crate) fn capture(&self) -> Result<JsonlSourceSnapshot> {
        self.capture_optional()?.ok_or_else(|| {
            BeadsError::Config(format!(
                "Pinned JSONL leaf {} does not exist",
                external_path_descriptor(&self.display_path)
            ))
        })
    }
}

#[cfg(windows)]
impl PinnedJsonlName {
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;

    fn open_relative_regular_once_with_share_mode(&self, share_mode: u32) -> Result<Option<File>> {
        use cap_primitives::fs::{FollowSymlinks, OpenOptions, OpenOptionsExt, open};

        let descriptor = external_path_descriptor(&self.display_path);
        let mut options = OpenOptions::new();
        options.read(true);
        options._cap_fs_ext_follow(FollowSymlinks::No);
        options.share_mode(share_mode);
        let file = match open(self.parent.as_file(), Path::new(&self.leaf), &options) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(BeadsError::Config(format!(
                    "Could not open pinned Windows JSONL leaf {descriptor} without following reparse points: {error}"
                )));
            }
        };
        regular_jsonl_fd_metadata(&file, &self.display_path)?;
        Ok(Some(file))
    }

    fn verify_relative_identity_with_share_mode(
        &self,
        expected: JsonlFileIdentity,
        share_mode: u32,
    ) -> Result<()> {
        let Some(observed) = self.open_relative_regular_once_with_share_mode(share_mode)? else {
            return Err(BeadsError::SyncConflict {
                message: "Pinned Windows JSONL leaf disappeared during identity verification"
                    .to_string(),
            });
        };
        let observed = windows_jsonl_file_identity(&observed, &self.display_path)?;
        if observed != expected {
            return Err(BeadsError::SyncConflict {
                message:
                    "Pinned Windows JSONL leaf changed between capability-relative open and identity verification"
                        .to_string(),
            });
        }
        Ok(())
    }

    fn verify_relative_identity(&self, expected: JsonlFileIdentity) -> Result<()> {
        self.verify_relative_identity_with_share_mode(expected, Self::FILE_SHARE_READ)
    }

    /// Opens an optional regular Windows leaf relative to the retained parent.
    ///
    /// The handle shares reads only. Existing writers prevent the open, and
    /// after it succeeds new writers, renames, and deletions remain blocked
    /// until the returned handle is closed.
    pub(crate) fn open_optional_regular(&self) -> Result<Option<OpenedJsonlSource>> {
        let Some(file) = self.open_relative_regular_once_with_share_mode(Self::FILE_SHARE_READ)?
        else {
            return Ok(None);
        };
        let identity = windows_jsonl_file_identity(&file, &self.display_path)?;
        self.verify_relative_identity(identity)?;
        Ok(Some(OpenedJsonlSource { file, identity }))
    }

    /// Opens a regular Windows leaf for an exact authority identity check.
    ///
    /// Database and lock-sidecar handles legitimately remain open for writing
    /// while their authority is re-witnessed. Share reads and writes so this
    /// probe composes with those handles, but deliberately omit delete sharing:
    /// the opened leaf cannot be renamed or replaced until its stable file ID
    /// has been compared with the retained authority handle.
    fn open_optional_regular_for_authority_identity(&self) -> Result<Option<OpenedJsonlSource>> {
        let share_mode = Self::FILE_SHARE_READ | Self::FILE_SHARE_WRITE;
        let Some(file) = self.open_relative_regular_once_with_share_mode(share_mode)? else {
            return Ok(None);
        };
        let identity = windows_jsonl_file_identity(&file, &self.display_path)?;
        self.verify_relative_identity_with_share_mode(identity, share_mode)?;
        Ok(Some(OpenedJsonlSource { file, identity }))
    }

    /// Creates a new regular Windows sibling relative to the retained parent.
    ///
    /// `CREATE_NEW` provides the exact no-clobber allocation guarantee. The
    /// returned writable handle denies delete sharing, so the allocated name
    /// cannot be replaced while the caller stages and syncs its content.
    pub(crate) fn create_new_regular_if_absent(&self) -> Result<Option<File>> {
        use cap_primitives::fs::{FollowSymlinks, OpenOptions, OpenOptionsExt, open};

        let descriptor = external_path_descriptor(&self.display_path);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        options._cap_fs_ext_follow(FollowSymlinks::No);
        options.share_mode(Self::FILE_SHARE_READ | Self::FILE_SHARE_WRITE);
        let file = match open(self.parent.as_file(), Path::new(&self.leaf), &options) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(None),
            Err(error) => {
                return Err(BeadsError::Config(format!(
                    "Could not create pinned Windows JSONL leaf {descriptor}: {error}"
                )));
            }
        };
        regular_jsonl_fd_metadata(&file, &self.display_path)?;
        let identity = windows_jsonl_file_identity(&file, &self.display_path)?;
        self.verify_relative_identity_with_share_mode(
            identity,
            Self::FILE_SHARE_READ | Self::FILE_SHARE_WRITE,
        )?;
        Ok(Some(file))
    }

    /// Creates a new regular sibling and fails if its exact name exists.
    #[cfg(test)]
    pub(crate) fn create_new_regular(&self) -> Result<File> {
        self.create_new_regular_if_absent()?.ok_or_else(|| {
            BeadsError::Config(format!(
                "Pinned Windows JSONL leaf already exists: {}",
                external_path_descriptor(&self.display_path)
            ))
        })
    }

    /// Atomically publishes this exact regular generation at a missing sibling.
    ///
    /// Windows hard-link creation is an atomic no-replace namespace operation.
    /// A read-only, no-write/no-delete-share handle pins the source generation
    /// across the link and both names are identity-checked afterward. The
    /// source name is intentionally retained: current safe dependencies do not
    /// expose by-handle disposition, so deleting it after closing the pinned
    /// handle would reintroduce a hostile-swap race.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn link_regular_no_replace_to(
        &self,
        destination: &Self,
    ) -> Result<JsonlFileIdentity> {
        use cap_primitives::fs::hard_link;

        if self.parent.identity() != destination.parent.identity() {
            return Err(BeadsError::SyncConflict {
                message:
                    "Windows no-replace JSONL publication names do not share one retained parent capability"
                        .to_string(),
            });
        }

        self.parent.verify_route()?;
        let source = self
            .open_optional_regular()?
            .ok_or_else(|| BeadsError::SyncConflict {
                message:
                    "Pinned Windows staged JSONL generation disappeared before no-replace publication"
                        .to_string(),
            })?;
        let source_identity = source.identity();

        hard_link(
            self.parent.as_file(),
            Path::new(&self.leaf),
            destination.parent.as_file(),
            Path::new(&destination.leaf),
        )
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                BeadsError::SyncConflict {
                    message:
                        "JSONL appeared before atomic Windows no-replace publication; refusing to overwrite it"
                            .to_string(),
                }
            } else {
                BeadsError::Io(error)
            }
        })?;

        let published =
            destination
                .open_optional_regular()?
                .ok_or_else(|| BeadsError::SyncConflict {
                    message:
                        "Atomically linked Windows JSONL generation disappeared before verification"
                            .to_string(),
                })?;
        if published.identity() != source_identity {
            return Err(BeadsError::SyncConflict {
                message:
                    "Windows no-replace JSONL publication did not preserve the staged file identity"
                        .to_string(),
            });
        }
        self.verify_relative_identity(source_identity)?;
        destination.verify_relative_identity(source_identity)?;
        self.parent.verify_route()?;
        Ok(source_identity)
    }

    /// Captures the exact current generation of this pinned leaf, if present.
    pub(crate) fn capture_optional(&self) -> Result<Option<JsonlSourceSnapshot>> {
        self.open_optional_regular()?
            .map(|opened| {
                capture_opened_jsonl_source_snapshot_with_verifier(
                    &self.display_path,
                    opened,
                    None,
                    |identity| self.verify_relative_identity(identity),
                )
            })
            .transpose()
    }

    /// Captures the exact current generation of this pinned leaf.
    pub(crate) fn capture(&self) -> Result<JsonlSourceSnapshot> {
        self.capture_optional()?.ok_or_else(|| {
            BeadsError::Config(format!(
                "Pinned Windows JSONL leaf {} does not exist",
                external_path_descriptor(&self.display_path)
            ))
        })
    }
}

#[cfg(not(any(unix, windows)))]
impl PinnedJsonlName {
    pub(crate) fn create_new_regular_if_absent(&self) -> Result<Option<File>> {
        Err(BeadsError::Config(
            "Pinned JSONL file creation is unavailable on this platform".to_string(),
        ))
    }

    #[cfg(test)]
    pub(crate) fn create_new_regular(&self) -> Result<File> {
        Err(BeadsError::Config(
            "Pinned JSONL file creation is unavailable on this platform".to_string(),
        ))
    }

    pub(crate) fn capture_optional(&self) -> Result<Option<JsonlSourceSnapshot>> {
        Err(BeadsError::Config(
            "Pinned JSONL source capture is unavailable on this platform".to_string(),
        ))
    }

    pub(crate) fn capture(&self) -> Result<JsonlSourceSnapshot> {
        Err(BeadsError::Config(
            "Pinned JSONL source capture is unavailable on this platform".to_string(),
        ))
    }
}

/// Pins the parent directory and exact leaf for a JSONL target.
///
/// Existing leaves must be regular files. Missing leaves are accepted so the
/// returned capability can be used for atomic creation.
#[cfg(unix)]
pub(crate) fn pin_jsonl_target(path: &Path) -> Result<PinnedJsonlName> {
    let absolute_target = absolute_jsonl_source_path(path)?;
    let leaf = absolute_target.file_name().ok_or_else(|| {
        BeadsError::Config(format!(
            "JSONL target {} has no leaf name",
            external_path_descriptor(path)
        ))
    })?;
    validate_pinned_jsonl_leaf(leaf)?;
    let parent_path = absolute_target.parent().ok_or_else(|| {
        BeadsError::Config(format!(
            "JSONL target {} has no parent directory",
            external_path_descriptor(path)
        ))
    })?;
    let directory = open_jsonl_directory_via_stable_route(path, parent_path)?;
    let identity = jsonl_file_identity(&directory.metadata().map_err(|error| {
        BeadsError::Config(format!(
            "Could not inspect pinned JSONL parent {}: {error}",
            external_path_descriptor(path)
        ))
    })?);
    let parent = std::sync::Arc::new(PinnedJsonlParent {
        directory,
        canonical_path: parent_path.to_path_buf(),
        identity,
    });
    let pinned = PinnedJsonlName {
        parent,
        leaf: leaf.to_os_string(),
        display_path: absolute_target,
    };
    pinned.parent.verify_route()?;
    let _ = pinned.open_optional_regular()?;
    pinned.parent.verify_route()?;
    Ok(pinned)
}

#[cfg(windows)]
fn pin_windows_name_without_leaf_open(path: &Path) -> Result<PinnedJsonlName> {
    let absolute_target = absolute_jsonl_source_path(path)?;
    let leaf = absolute_target.file_name().ok_or_else(|| {
        BeadsError::Config(format!(
            "JSONL target {} has no leaf name",
            external_path_descriptor(path)
        ))
    })?;
    validate_pinned_jsonl_leaf(leaf)?;
    let parent_path = absolute_target.parent().ok_or_else(|| {
        BeadsError::Config(format!(
            "JSONL target {} has no parent directory",
            external_path_descriptor(path)
        ))
    })?;
    let directory = open_jsonl_directory_via_stable_route(path, parent_path)?;
    let identity = windows_jsonl_file_identity(&directory, parent_path)?;
    let parent = std::sync::Arc::new(PinnedJsonlParent {
        directory,
        canonical_path: parent_path.to_path_buf(),
        identity,
    });
    let pinned = PinnedJsonlName {
        parent,
        leaf: leaf.to_os_string(),
        display_path: absolute_target,
    };
    pinned.parent.verify_route()?;
    Ok(pinned)
}

#[cfg(windows)]
pub(crate) fn pin_jsonl_target(path: &Path) -> Result<PinnedJsonlName> {
    let pinned = pin_windows_name_without_leaf_open(path)?;
    let _ = pinned.open_optional_regular()?;
    pinned.parent.verify_route()?;
    Ok(pinned)
}

/// Opens one Windows authority path through a retained no-follow parent
/// capability and retains the delete-denying leaf handle.
///
/// Unlike [`pin_jsonl_target`], this probe shares writes because database and
/// lock-sidecar handles remain writable while their authority is verified. It
/// still denies delete sharing, so the named leaf cannot be replaced until the
/// caller has compared its identity and drops the returned guard.
#[cfg(windows)]
pub(crate) fn open_regular_authority_source(path: &Path) -> Result<Option<OpenedJsonlSource>> {
    let pinned = pin_windows_name_without_leaf_open(path)?;
    let opened = pinned.open_optional_regular_for_authority_identity()?;
    pinned.parent.verify_route()?;
    Ok(opened)
}

/// Convenience identity-only probe for callers that do not compare against a
/// second retained handle. Exact authority comparisons must keep the source
/// returned by [`open_regular_authority_source`] alive through the comparison.
#[cfg(windows)]
pub(super) fn open_regular_authority_identity(path: &Path) -> Result<Option<JsonlFileIdentity>> {
    Ok(open_regular_authority_source(path)?.map(|source| source.identity()))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn pin_jsonl_target(_path: &Path) -> Result<PinnedJsonlName> {
    Err(BeadsError::Config(
        "Pinned JSONL parent handles are unavailable on this platform".to_string(),
    ))
}

/// A securely opened JSONL source and the stable identity observed on its fd.
///
/// Keeping the identity beside the `File` makes it possible for callers to
/// retain an auditable witness for the exact filesystem object they read.
#[cfg(any(unix, windows))]
#[derive(Debug)]
pub struct OpenedJsonlSource {
    file: File,
    identity: JsonlFileIdentity,
}

#[cfg(any(unix, windows))]
impl OpenedJsonlSource {
    /// Borrows the securely opened file.
    #[must_use]
    pub const fn as_file(&self) -> &File {
        &self.file
    }

    /// Returns the stable identity captured from the opened fd.
    #[must_use]
    pub const fn identity(&self) -> JsonlFileIdentity {
        self.identity
    }

    /// Consumes the wrapper and returns the securely opened file.
    #[must_use]
    pub fn into_file(self) -> File {
        self.file
    }
}

fn regular_jsonl_fd_metadata(file: &File, path: &Path) -> Result<std::fs::Metadata> {
    let descriptor = external_path_descriptor(path);
    let metadata = file.metadata().map_err(|err| {
        BeadsError::Config(format!(
            "Failed to read metadata on opened JSONL fd for {descriptor}: {err}"
        ))
    })?;

    if !metadata.is_file() {
        return Err(BeadsError::Config(format!(
            "Opened fd for {descriptor} is not a regular file (possible TOCTOU swap after path validation)"
        )));
    }

    Ok(metadata)
}

#[cfg(unix)]
fn jsonl_file_identity(metadata: &std::fs::Metadata) -> JsonlFileIdentity {
    use std::os::unix::fs::MetadataExt;

    JsonlFileIdentity {
        device_id: metadata.dev(),
        inode: metadata.ino(),
    }
}

#[cfg(windows)]
pub(super) fn windows_jsonl_file_identity(file: &File, path: &Path) -> Result<JsonlFileIdentity> {
    use cap_primitives::fs::{_WindowsByHandle, Metadata};

    let descriptor = external_path_descriptor(path);
    let metadata = Metadata::from_file(file).map_err(|error| {
        BeadsError::Config(format!(
            "Could not inspect the stable Windows file identity for {descriptor}: {error}"
        ))
    })?;
    let volume_serial_number =
        _WindowsByHandle::volume_serial_number(&metadata).ok_or_else(|| {
            BeadsError::Config(format!(
                "Windows volume serial number is unavailable for {descriptor}"
            ))
        })?;
    let file_index = _WindowsByHandle::file_index(&metadata).ok_or_else(|| {
        BeadsError::Config(format!(
            "Windows file index is unavailable for {descriptor}"
        ))
    })?;
    Ok(JsonlFileIdentity {
        device_id: u64::from(volume_serial_number),
        inode: file_index,
    })
}

#[cfg(any(unix, windows))]
fn absolute_jsonl_source_path(path: &Path) -> Result<PathBuf> {
    let descriptor = external_path_descriptor(path);
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(BeadsError::Config(format!(
            "{descriptor} contains traversal sequences"
        )));
    }

    let anchored = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                BeadsError::Config(format!(
                    "Could not resolve JSONL source {descriptor} against the current directory: {error}"
                ))
            })?
            .join(path)
    };

    normalize_path_lexically(&anchored).ok_or_else(|| {
        BeadsError::Config(format!(
            "Could not normalize JSONL source {descriptor} without escaping its filesystem root"
        ))
    })
}

#[cfg(unix)]
fn reject_symlinked_jsonl_source_route(absolute_path: &Path, display_path: &Path) -> Result<()> {
    let descriptor = external_path_descriptor(display_path);

    for (depth, component_path) in absolute_path.ancestors().enumerate() {
        let metadata = match std::fs::symlink_metadata(component_path) {
            Ok(metadata) => metadata,
            // A leaf that names no file is not a symlink. The caller decides
            // what an unlinked source means.
            Err(error) if depth == 0 && error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(BeadsError::Config(format!(
                    "Could not inspect the filesystem route for JSONL source {descriptor}: {error}"
                )));
            }
        };

        if metadata.file_type().is_symlink() {
            let route_part = if depth == 0 {
                "source leaf"
            } else {
                "parent component"
            };
            return Err(BeadsError::Config(format!(
                "JSONL {route_part} for {descriptor} must not be a symlink"
            )));
        }
    }

    Ok(())
}

#[cfg(unix)]
fn verify_jsonl_source_path_identity(
    absolute_path: &Path,
    display_path: &Path,
    fd_identity: JsonlFileIdentity,
) -> Result<()> {
    if jsonl_source_path_names(absolute_path, display_path, fd_identity)? {
        Ok(())
    } else {
        Err(jsonl_source_identity_changed(display_path))
    }
}

#[cfg(unix)]
fn jsonl_source_identity_changed(display_path: &Path) -> BeadsError {
    BeadsError::Config(format!(
        "JSONL source {} changed between secure open and identity verification",
        external_path_descriptor(display_path)
    ))
}

/// Whether the route still names the file identified by `fd_identity`.
///
/// `Ok(false)` means the path now names a different regular file, which is
/// what a concurrent atomic replacement (`rename` over the path) looks like,
/// or no file at all: the opened file was unlinked, as `git checkout` does
/// before it creates the new file. A symlinked route, a non-regular leaf, or
/// an unreadable route is an error.
#[cfg(unix)]
fn jsonl_source_path_names(
    absolute_path: &Path,
    display_path: &Path,
    fd_identity: JsonlFileIdentity,
) -> Result<bool> {
    let descriptor = external_path_descriptor(display_path);
    reject_symlinked_jsonl_source_route(absolute_path, display_path)?;

    let path_metadata = match std::fs::symlink_metadata(absolute_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(BeadsError::Config(format!(
                "Could not re-read filesystem identity for JSONL source {descriptor}: {error}"
            )));
        }
    };
    if !path_metadata.is_file() {
        return Err(BeadsError::Config(format!(
            "Filesystem path for JSONL source {descriptor} is not a regular file"
        )));
    }

    Ok(jsonl_file_identity(&path_metadata) == fd_identity)
}

#[cfg(unix)]
fn open_jsonl_source_via_stable_route(path: &Path, absolute_path: &Path) -> Result<Option<File>> {
    use rustix::fs::{CWD, Mode, OFlags, openat};
    use rustix::io::Errno;

    let descriptor = external_path_descriptor(path);
    let leaf_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    // Every directory on the way to the leaf is a traversal-only anchor (see
    // `STABLE_ROUTE_TRAVERSAL_FLAGS`); only the regular-file leaf is opened
    // for reading.
    let mut route = openat(CWD, "/", STABLE_ROUTE_TRAVERSAL_FLAGS, Mode::empty()).map_err(
        |error| {
            BeadsError::Config(format!(
                "Could not open the filesystem root while securing JSONL source {descriptor}: {error}"
            ))
        },
    )?;
    let mut components = absolute_path.components().peekable();
    if !matches!(components.next(), Some(std::path::Component::RootDir)) {
        return Err(BeadsError::Config(format!(
            "Could not anchor JSONL source {descriptor} at the filesystem root"
        )));
    }
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            return Err(BeadsError::Config(format!(
                "JSONL source {descriptor} contains an unsupported filesystem route component"
            )));
        };
        let is_leaf = components.peek().is_none();
        let flags = if is_leaf {
            leaf_flags
        } else {
            STABLE_ROUTE_TRAVERSAL_FLAGS
        };
        route = match openat(&route, name, flags, Mode::empty()) {
            Ok(next) => next,
            Err(Errno::NOENT) if is_leaf => return Ok(None),
            Err(error) if is_leaf && error == Errno::LOOP => {
                return Err(BeadsError::Config(format!(
                    "JSONL source leaf for {descriptor} must not be a symlink"
                )));
            }
            Err(error) if !is_leaf && (error == Errno::LOOP || error == Errno::NOTDIR) => {
                return Err(BeadsError::Config(format!(
                    "JSONL parent component for {descriptor} must not be a symlink and must be a directory"
                )));
            }
            Err(error) => {
                return Err(BeadsError::Config(format!(
                    "Could not securely traverse JSONL source {descriptor}: {error}"
                )));
            }
        };
    }
    Ok(Some(File::from(route)))
}

#[cfg(unix)]
fn finish_opened_jsonl_source(
    path: &Path,
    absolute_path: &Path,
    file: File,
) -> Result<OpenedJsonlSource> {
    let identity = jsonl_file_identity(&regular_jsonl_fd_metadata(&file, path)?);
    verify_jsonl_source_path_identity(absolute_path, path, identity)?;
    Ok(OpenedJsonlSource { file, identity })
}

#[cfg(unix)]
fn open_jsonl_source_nofollow_impl<F>(path: &Path, after_open: F) -> Result<OpenedJsonlSource>
where
    F: FnOnce() -> std::io::Result<()>,
{
    let descriptor = external_path_descriptor(path);
    let absolute_path = absolute_jsonl_source_path(path)?;
    let file = open_jsonl_source_via_stable_route(path, &absolute_path)?
        .ok_or_else(|| BeadsError::Config(format!("JSONL source {descriptor} does not exist")))?;

    after_open().map_err(|error| {
        BeadsError::Config(format!(
            "Post-open JSONL source verification hook failed for {descriptor}: {error}"
        ))
    })?;
    finish_opened_jsonl_source(path, &absolute_path, file)
}

#[cfg(windows)]
fn open_jsonl_source_nofollow_impl<F>(path: &Path, after_open: F) -> Result<OpenedJsonlSource>
where
    F: FnOnce() -> std::io::Result<()>,
{
    let descriptor = external_path_descriptor(path);
    let pinned = pin_jsonl_target(path)?;
    let opened = pinned
        .open_optional_regular()?
        .ok_or_else(|| BeadsError::Config(format!("JSONL source {descriptor} does not exist")))?;

    after_open().map_err(|error| {
        BeadsError::Config(format!(
            "Post-open Windows JSONL source verification hook failed for {descriptor}: {error}"
        ))
    })?;
    pinned.verify_relative_identity(opened.identity())?;
    pinned.parent.verify_route()?;
    Ok(opened)
}

/// Opens an existing JSONL source without following symlinks.
///
/// This platform capability primitive:
///
/// 1. rejects traversal and opens every route component relative to a retained
///    parent handle without following symlinks or Windows reparse points;
/// 2. opens read-only and retains the exact opened generation;
/// 3. requires the opened fd to identify a regular file; and
/// 4. compares the handle's stable filesystem identity with a fresh
///    capability-relative lookup.
///
/// The returned `File` remains authoritative even if the path is replaced
/// after this function returns.
///
/// # Errors
///
/// Returns `BeadsError::Config` if the path cannot be inspected or securely
/// opened, names a symlink or non-regular file, or changes during the
/// open-and-verify sequence.
#[cfg(any(unix, windows))]
pub fn open_jsonl_source_nofollow(path: &Path) -> Result<OpenedJsonlSource> {
    open_jsonl_source_nofollow_impl(path, || Ok(()))
}

#[cfg(windows)]
fn open_optional_jsonl_source_nofollow(path: &Path) -> Result<Option<OpenedJsonlSource>> {
    pin_jsonl_target(path)?.open_optional_regular()
}

/// Exact immutable content captured from one securely opened JSONL file.
///
/// Every parser, hash, prefix probe, and import phase for a logical operation
/// can open an independent reader on this value instead of reopening a mutable
/// path. Unix and Windows snapshots use a private temporary spool so
/// arbitrarily large or sparse sources do not require a whole-file heap
/// allocation. The snapshot deliberately keeps the exact raw digest separate
/// from higher-level canonical content hashes: whitespace-only changes still
/// matter to overwrite guards.
#[derive(Debug)]
pub(crate) struct JsonlSourceSnapshot {
    display_path: PathBuf,
    #[cfg(any(unix, windows))]
    backing: File,
    #[cfg(not(any(unix, windows)))]
    bytes: Arc<[u8]>,
    raw_sha256: String,
    content_sha256: String,
    modified: SystemTime,
    size: u64,
    /// Inode change time `(secs, nsecs)` of the captured generation. Unlike
    /// `mtime`, userland cannot restore it, so it anchors the read-path
    /// freshness witness (GitHub #485).
    #[cfg(unix)]
    ctime: (i64, i64),
    #[cfg(any(unix, windows))]
    // The Windows receipt integration consumes this once sync/mod.rs enables
    // native publication; keep the capability witness without a broad allow.
    #[cfg_attr(windows, allow(dead_code))]
    identity: JsonlFileIdentity,
}

impl JsonlSourceSnapshot {
    #[must_use]
    pub(crate) fn display_path(&self) -> &Path {
        &self.display_path
    }

    #[cfg(any(unix, windows))]
    pub(crate) fn reader(&self) -> std::io::BufReader<JsonlSnapshotReader<'_>> {
        std::io::BufReader::new(JsonlSnapshotReader {
            file: &self.backing,
            offset: 0,
        })
    }

    #[cfg(not(any(unix, windows)))]
    pub(crate) fn reader(&self) -> std::io::BufReader<std::io::Cursor<&[u8]>> {
        std::io::BufReader::new(std::io::Cursor::new(self.bytes.as_ref()))
    }

    #[must_use]
    pub(crate) fn raw_sha256(&self) -> &str {
        &self.raw_sha256
    }

    #[must_use]
    pub(crate) fn content_sha256(&self) -> &str {
        &self.content_sha256
    }

    #[must_use]
    pub(crate) const fn modified(&self) -> SystemTime {
        self.modified
    }

    #[must_use]
    pub(crate) const fn size(&self) -> u64 {
        self.size
    }

    /// Inode change time `(secs, nsecs)` observed on the captured generation.
    #[cfg(unix)]
    #[must_use]
    pub(crate) const fn ctime(&self) -> (i64, i64) {
        self.ctime
    }

    #[cfg(any(unix, windows))]
    // See the field-level note: Windows path capture is implemented before
    // the higher-level publication receipt is wired into sync/mod.rs.
    #[cfg_attr(windows, allow(dead_code))]
    #[must_use]
    pub(crate) const fn identity(&self) -> JsonlFileIdentity {
        self.identity
    }
}

#[cfg(any(unix, windows))]
pub(crate) struct JsonlSnapshotReader<'a> {
    file: &'a File,
    offset: u64,
}

#[cfg(any(unix, windows))]
impl std::io::Read for JsonlSnapshotReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        #[cfg(unix)]
        use std::os::unix::fs::FileExt;
        #[cfg(windows)]
        use std::os::windows::fs::FileExt;

        #[cfg(unix)]
        let read = self.file.read_at(buffer, self.offset)?;
        #[cfg(windows)]
        let read = self.file.seek_read(buffer, self.offset)?;
        self.offset = self
            .offset
            .checked_add(read as u64)
            .ok_or_else(|| std::io::Error::other("JSONL snapshot reader offset overflow"))?;
        Ok(read)
    }
}

#[cfg(any(unix, windows))]
fn jsonl_capture_timeout() -> BeadsError {
    BeadsError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "immutable JSONL source capture exceeded its observation deadline",
    ))
}

#[cfg(any(unix, windows))]
fn ensure_jsonl_capture_deadline(deadline: Option<Instant>) -> Result<()> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(jsonl_capture_timeout());
    }
    Ok(())
}

#[cfg(any(unix, windows))]
struct DeadlineReader<R> {
    inner: R,
    deadline: Option<Instant>,
}

#[cfg(any(unix, windows))]
impl<R: std::io::Read> std::io::Read for DeadlineReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "immutable JSONL source capture exceeded its observation deadline",
            ));
        }
        let read = self.inner.read(buffer)?;
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "immutable JSONL source capture exceeded its observation deadline",
            ));
        }
        Ok(read)
    }
}

#[cfg(any(unix, windows))]
fn compute_snapshot_content_sha256(backing: &File, deadline: Option<Instant>) -> Result<String> {
    use std::io::BufRead;

    ensure_jsonl_capture_deadline(deadline)?;
    let mut reader = std::io::BufReader::new(DeadlineReader {
        inner: JsonlSnapshotReader {
            file: backing,
            offset: 0,
        },
        deadline,
    });
    let mut hasher = Sha256::new();
    let mut line = Vec::with_capacity(4096);
    loop {
        ensure_jsonl_capture_deadline(deadline)?;
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_ascii();
        if !trimmed.is_empty() {
            hasher.update(trimmed);
            hasher.update(b"\n");
        }
    }
    ensure_jsonl_capture_deadline(deadline)?;
    Ok(crate::util::hex_encode(&hasher.finalize()))
}

#[cfg(unix)]
fn jsonl_fd_stability_witness(metadata: &std::fs::Metadata) -> Result<(u64, SystemTime, i64, i64)> {
    use std::os::unix::fs::MetadataExt;

    Ok((
        metadata.len(),
        metadata.modified()?,
        metadata.ctime(),
        metadata.ctime_nsec(),
    ))
}

#[cfg(windows)]
fn jsonl_fd_stability_witness(metadata: &std::fs::Metadata) -> Result<(u64, SystemTime, u64, u64)> {
    use std::os::windows::fs::MetadataExt;

    Ok((
        metadata.file_size(),
        metadata.modified()?,
        metadata.last_write_time(),
        metadata.creation_time(),
    ))
}

/// Open the anonymous, never-linked file that backs an immutable JSONL
/// snapshot.
///
/// The backing lives beside the source (its parent directory is exactly where
/// `br` already holds write authority for locks, temp exports, and history),
/// so a sandbox that confines `br` to the workspace — Landlock via `nono`,
/// for one (#436) — never sees a write outside the tree. The process-wide
/// temp directory is only a fallback for read-only checkouts whose `.beads/`
/// cannot host even an unlinked file. `tempfile` uses `O_TMPFILE` where the
/// filesystem supports it and otherwise creates and immediately unlinks a
/// random name, so nothing is left behind on either route.
///
/// [`SnapshotBacking::ProcessTempFirst`] reverses the preference for private
/// read-only captures, which must not write inside `.beads/` at all (#613).
fn open_private_snapshot_backing(
    parent: Option<&Path>,
    backing: SnapshotBacking,
) -> std::io::Result<File> {
    let parent = parent.filter(|dir| !dir.as_os_str().is_empty());
    let both_failed = |beside_error: std::io::Error, global_error: std::io::Error| {
        std::io::Error::new(
            global_error.kind(),
            format!(
                "neither the source directory ({beside_error}) nor the temp directory \
                 ({global_error}) could host the snapshot"
            ),
        )
    };
    match (backing, parent) {
        (_, None) => tempfile::tempfile(),
        (SnapshotBacking::BesideSource, Some(dir)) => {
            tempfile::tempfile_in(dir).or_else(|beside_error| {
                tempfile::tempfile().map_err(|global_error| both_failed(beside_error, global_error))
            })
        }
        (SnapshotBacking::ProcessTempFirst, Some(dir)) => {
            tempfile::tempfile().or_else(|global_error| {
                tempfile::tempfile_in(dir)
                    .map_err(|beside_error| both_failed(beside_error, global_error))
            })
        }
    }
}

/// Where the anonymous backing of a JSONL snapshot is created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapshotBacking {
    /// Beside the source, inside the workspace a sandbox already lets `br`
    /// write (#436); the process temp directory is the fallback.
    BesideSource,
    /// The process temp directory first, beside the source only as the
    /// fallback. JSONL-only reads use it: they already build their private
    /// database in the temp directory, and a read must not create files
    /// (even unlinked ones) under `.beads/`, where watchers see them (#613).
    ProcessTempFirst,
}

/// Why one attempt to capture a JSONL generation produced no snapshot.
#[cfg(any(unix, windows))]
enum CaptureAttemptError {
    /// The source was modified while it was read, or its path stopped naming
    /// the opened file (an atomic replacement). A fresh open can observe one
    /// stable generation.
    Changed(BeadsError),
    /// Anything else: an unsafe route, an I/O failure, an exceeded deadline.
    Failed(BeadsError),
}

#[cfg(any(unix, windows))]
impl CaptureAttemptError {
    fn into_error(self) -> BeadsError {
        match self {
            Self::Changed(error) | Self::Failed(error) => error,
        }
    }
}

#[cfg(any(unix, windows))]
impl From<BeadsError> for CaptureAttemptError {
    fn from(error: BeadsError) -> Self {
        Self::Failed(error)
    }
}

#[cfg(any(unix, windows))]
impl From<std::io::Error> for CaptureAttemptError {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.into())
    }
}

/// Captures one exact, stable JSONL source generation without following
/// symlinks.
///
/// The secure fd is opened once, copied through a fixed-size buffer into a
/// private anonymous backing file, and checked for ordinary in-place mutation
/// before the path-to-fd identity is checked again. Callers must perform every
/// semantic pass through `reader()` rather than reopening `display_path()`.
///
/// # Errors
///
/// Returns a deterministic configuration or synchronization error when the
/// source is unsafe, changes during capture, cannot be represented in memory,
/// or cannot be read completely.
#[cfg(any(unix, windows))]
fn capture_opened_jsonl_source_snapshot_with_verifier<VerifyIdentity>(
    path: &Path,
    opened: OpenedJsonlSource,
    deadline: Option<Instant>,
    verify_identity: VerifyIdentity,
) -> Result<JsonlSourceSnapshot>
where
    VerifyIdentity: FnOnce(JsonlFileIdentity) -> Result<()>,
{
    capture_opened_jsonl_source_attempt(
        path,
        opened,
        deadline,
        SnapshotBacking::BesideSource,
        |identity| verify_identity(identity).map_err(CaptureAttemptError::Failed),
    )
    .map_err(CaptureAttemptError::into_error)
}

/// One capture of an opened JSONL source; see
/// [`capture_opened_jsonl_source_snapshot_with_verifier`]. A modification
/// observed while reading is reported as [`CaptureAttemptError::Changed`], as
/// is whatever `verify_identity` reports that way.
#[cfg(any(unix, windows))]
fn capture_opened_jsonl_source_attempt<VerifyIdentity>(
    path: &Path,
    opened: OpenedJsonlSource,
    deadline: Option<Instant>,
    backing_placement: SnapshotBacking,
    verify_identity: VerifyIdentity,
) -> std::result::Result<JsonlSourceSnapshot, CaptureAttemptError>
where
    VerifyIdentity: FnOnce(JsonlFileIdentity) -> std::result::Result<(), CaptureAttemptError>,
{
    use std::io::{Read, Write};

    super::io_stats::record_source_open();
    ensure_jsonl_capture_deadline(deadline)?;
    let identity = opened.identity();
    let before_metadata = regular_jsonl_fd_metadata(opened.as_file(), path)?;
    let before_witness = jsonl_fd_stability_witness(&before_metadata)?;
    ensure_jsonl_capture_deadline(deadline)?;
    let mut backing =
        open_private_snapshot_backing(path.parent(), backing_placement).map_err(|error| {
            BeadsError::Config(format!(
                "Could not create private backing for JSONL source {}: {error}",
                external_path_descriptor(path)
            ))
        })?;
    ensure_jsonl_capture_deadline(deadline)?;
    let mut file = opened.into_file();
    let mut hasher = Sha256::new();
    let mut remaining = before_metadata.len();
    let mut buffer = vec![0_u8; 64 * 1024];
    while remaining > 0 {
        ensure_jsonl_capture_deadline(deadline)?;
        let wanted = usize::try_from(remaining.min(buffer.len() as u64))
            .expect("bounded snapshot read size fits usize");
        let read = file.read(&mut buffer[..wanted])?;
        ensure_jsonl_capture_deadline(deadline)?;
        if read == 0 {
            return Err(CaptureAttemptError::Changed(BeadsError::SyncConflict {
                message:
                    "JSONL source became shorter while its immutable snapshot was being captured"
                        .to_string(),
            }));
        }
        backing.write_all(&buffer[..read])?;
        ensure_jsonl_capture_deadline(deadline)?;
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    ensure_jsonl_capture_deadline(deadline)?;
    let mut eof_probe = [0_u8; 1];
    if file.read(&mut eof_probe)? != 0 {
        return Err(CaptureAttemptError::Changed(BeadsError::SyncConflict {
            message: "JSONL source grew while its immutable snapshot was being captured"
                .to_string(),
        }));
    }
    ensure_jsonl_capture_deadline(deadline)?;
    let after_metadata = regular_jsonl_fd_metadata(&file, path)?;
    let after_witness = jsonl_fd_stability_witness(&after_metadata)?;
    if before_witness != after_witness {
        // Unlinking the file also changes its ctime, so an atomic replacement
        // of the path during the read lands here as well (GitHub #578).
        return Err(CaptureAttemptError::Changed(BeadsError::SyncConflict {
            message: "JSONL source changed while its immutable snapshot was being captured"
                .to_string(),
        }));
    }

    ensure_jsonl_capture_deadline(deadline)?;
    verify_identity(identity)?;
    ensure_jsonl_capture_deadline(deadline)?;
    let content_sha256 = compute_snapshot_content_sha256(&backing, deadline)?;
    ensure_jsonl_capture_deadline(deadline)?;

    Ok(JsonlSourceSnapshot {
        display_path: path.to_path_buf(),
        backing,
        raw_sha256: crate::util::hex_encode(&hasher.finalize()),
        content_sha256,
        modified: before_witness.1,
        size: before_witness.0,
        #[cfg(unix)]
        ctime: (before_witness.2, before_witness.3),
        identity,
    })
}

/// How many fresh opens a path capture makes while other processes keep
/// replacing or rewriting the source (GitHub #578).
#[cfg(unix)]
const JSONL_CAPTURE_MAX_ATTEMPTS: u32 = 12;

/// Longest pause between two capture attempts. The first retry is immediate:
/// a replacement has just been installed, so the next one is furthest away.
#[cfg(unix)]
const JSONL_CAPTURE_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_millis(32);

/// Opens and captures the generation the path names, if it exists, retrying
/// with a fresh open while the source is modified or atomically replaced
/// during the capture.
///
/// Writers publish `issues.jsonl` by renaming a complete file over it, and a
/// reader holds no lock against them. Every returned snapshot is still a
/// generation the path named when its identity was verified; a retry only
/// moves the read to a newer complete generation. `None` means the path
/// named no file when the first attempt opened it; a source that disappears
/// after an attempt found it is retried like any other change. A source that
/// keeps changing for every attempt is reported as a synchronization conflict.
#[cfg(unix)]
fn capture_optional_jsonl_source_with_retry(
    path: &Path,
    deadline: Option<Instant>,
) -> Result<Option<JsonlSourceSnapshot>> {
    capture_optional_jsonl_source_with_retry_backed(path, deadline, SnapshotBacking::BesideSource)
}

#[cfg(unix)]
fn capture_optional_jsonl_source_with_retry_backed(
    path: &Path,
    deadline: Option<Instant>,
    backing: SnapshotBacking,
) -> Result<Option<JsonlSourceSnapshot>> {
    capture_with_retry(path, deadline, || {
        capture_optional_jsonl_source_attempt_backed(path, deadline, backing, &mut || Ok(()))
    })
}

/// `after_read` runs in every attempt once the source has been copied and
/// found unmodified, just before its path identity is verified again. Tests
/// use it to replace the source at that exact point.
#[cfg(all(unix, test))]
fn capture_optional_jsonl_source_with_retry_impl<AfterRead>(
    path: &Path,
    deadline: Option<Instant>,
    mut after_read: AfterRead,
) -> Result<Option<JsonlSourceSnapshot>>
where
    AfterRead: FnMut() -> std::io::Result<()>,
{
    capture_with_retry(path, deadline, || {
        capture_optional_jsonl_source_attempt(path, deadline, &mut after_read)
    })
}

#[cfg(unix)]
fn capture_with_retry<Attempt>(
    path: &Path,
    deadline: Option<Instant>,
    mut attempt: Attempt,
) -> Result<Option<JsonlSourceSnapshot>>
where
    Attempt: FnMut() -> std::result::Result<Option<JsonlSourceSnapshot>, CaptureAttemptError>,
{
    let mut backoff = std::time::Duration::ZERO;
    for attempt_number in 1..=JSONL_CAPTURE_MAX_ATTEMPTS {
        let change = match attempt() {
            // Every retry follows an attempt that found the source and saw it
            // change, so a missing path now is one more step of that change,
            // not an absent source. `git checkout` unlinks the old file and
            // creates the new one only after inflating its blob. Reporting
            // the source missing would let a `--no-db` read answer with an
            // empty issue list instead of either generation.
            Ok(None) if attempt_number > 1 => jsonl_source_vanished_during_capture(path),
            Ok(snapshot) => return Ok(snapshot),
            Err(CaptureAttemptError::Failed(error)) => return Err(error),
            Err(CaptureAttemptError::Changed(error)) => error,
        };
        if attempt_number == JSONL_CAPTURE_MAX_ATTEMPTS {
            return Err(BeadsError::JsonlSourceUnstable {
                path: external_path_descriptor(path),
                attempts: JSONL_CAPTURE_MAX_ATTEMPTS,
            });
        }
        debug!(
            attempt = attempt_number,
            reason = %change,
            "JSONL source changed during capture; retrying with a fresh open"
        );
        ensure_jsonl_capture_deadline(deadline)?;
        if !backoff.is_zero() {
            let pause = deadline.map_or(backoff, |deadline| {
                backoff.min(deadline.saturating_duration_since(Instant::now()))
            });
            std::thread::sleep(pause);
        }
        backoff = (backoff * 2)
            .max(std::time::Duration::from_millis(1))
            .min(JSONL_CAPTURE_MAX_BACKOFF);
    }
    unreachable!("the final capture attempt always returns")
}

#[cfg(unix)]
fn jsonl_source_vanished_during_capture(display_path: &Path) -> BeadsError {
    BeadsError::Config(format!(
        "JSONL source {} disappeared while a replacement was being captured",
        external_path_descriptor(display_path)
    ))
}

/// One open-and-capture of the generation the path names. A path that names
/// a different file after the open, or after the read, is a concurrent
/// replacement ([`CaptureAttemptError::Changed`]).
#[cfg(all(unix, test))]
fn capture_optional_jsonl_source_attempt(
    path: &Path,
    deadline: Option<Instant>,
    after_read: &mut dyn FnMut() -> std::io::Result<()>,
) -> std::result::Result<Option<JsonlSourceSnapshot>, CaptureAttemptError> {
    capture_optional_jsonl_source_attempt_backed(
        path,
        deadline,
        SnapshotBacking::BesideSource,
        after_read,
    )
}

#[cfg(unix)]
fn capture_optional_jsonl_source_attempt_backed(
    path: &Path,
    deadline: Option<Instant>,
    backing: SnapshotBacking,
    after_read: &mut dyn FnMut() -> std::io::Result<()>,
) -> std::result::Result<Option<JsonlSourceSnapshot>, CaptureAttemptError> {
    let still_named = |absolute_path: &Path,
                       identity: JsonlFileIdentity|
     -> std::result::Result<(), CaptureAttemptError> {
        if jsonl_source_path_names(absolute_path, path, identity)? {
            Ok(())
        } else {
            Err(CaptureAttemptError::Changed(jsonl_source_identity_changed(
                path,
            )))
        }
    };

    ensure_jsonl_capture_deadline(deadline)?;
    let absolute_path = absolute_jsonl_source_path(path)?;
    ensure_jsonl_capture_deadline(deadline)?;
    let Some(file) = open_jsonl_source_via_stable_route(path, &absolute_path)? else {
        return Ok(None);
    };
    let identity = jsonl_file_identity(&regular_jsonl_fd_metadata(&file, path)?);
    still_named(&absolute_path, identity)?;
    ensure_jsonl_capture_deadline(deadline)?;
    capture_opened_jsonl_source_attempt(
        path,
        OpenedJsonlSource { file, identity },
        deadline,
        backing,
        |identity| {
            after_read()?;
            still_named(&absolute_path, identity)
        },
    )
    .map(Some)
}

#[cfg(windows)]
fn capture_opened_jsonl_source_snapshot(
    path: &Path,
    opened: OpenedJsonlSource,
) -> Result<JsonlSourceSnapshot> {
    let pinned = pin_jsonl_target(path)?;
    capture_opened_jsonl_source_snapshot_with_verifier(path, opened, None, |identity| {
        pinned.verify_relative_identity(identity)
    })
}

#[cfg(windows)]
fn capture_opened_jsonl_source_snapshot_until(
    path: &Path,
    opened: OpenedJsonlSource,
    deadline: Instant,
) -> Result<JsonlSourceSnapshot> {
    ensure_jsonl_capture_deadline(Some(deadline))?;
    let pinned = pin_jsonl_target(path)?;
    ensure_jsonl_capture_deadline(Some(deadline))?;
    capture_opened_jsonl_source_snapshot_with_verifier(path, opened, Some(deadline), |identity| {
        pinned.verify_relative_identity(identity)
    })
}

#[cfg(unix)]
pub(crate) fn capture_jsonl_source_snapshot(path: &Path) -> Result<JsonlSourceSnapshot> {
    capture_optional_jsonl_source_with_retry(path, None)?.ok_or_else(|| {
        BeadsError::Config(format!(
            "JSONL source {} does not exist",
            external_path_descriptor(path)
        ))
    })
}

#[cfg(windows)]
pub(crate) fn capture_jsonl_source_snapshot(path: &Path) -> Result<JsonlSourceSnapshot> {
    let opened = open_jsonl_source_nofollow(path)?;
    capture_opened_jsonl_source_snapshot(path, opened)
}

#[cfg(unix)]
pub(crate) fn capture_optional_jsonl_source_snapshot(
    path: &Path,
) -> Result<Option<JsonlSourceSnapshot>> {
    capture_optional_jsonl_source_with_retry(path, None)
}

/// Captures an optional generation for a private, read-only JSONL database
/// (`--no-db` reads). The snapshot is backed in the process temp directory,
/// where that private database already lives, so the read creates nothing
/// under the source directory; beside the source is only the fallback
/// (GitHub #613).
#[cfg(unix)]
pub(crate) fn capture_optional_jsonl_source_snapshot_for_private_read(
    path: &Path,
) -> Result<Option<JsonlSourceSnapshot>> {
    capture_optional_jsonl_source_with_retry_backed(path, None, SnapshotBacking::ProcessTempFirst)
}

/// See the Unix variant above.
#[cfg(windows)]
pub(crate) fn capture_optional_jsonl_source_snapshot_for_private_read(
    path: &Path,
) -> Result<Option<JsonlSourceSnapshot>> {
    open_optional_jsonl_source_nofollow(path)?
        .map(|opened| {
            let pinned = pin_jsonl_target(path)?;
            capture_opened_jsonl_source_attempt(
                path,
                opened,
                None,
                SnapshotBacking::ProcessTempFirst,
                |identity| {
                    pinned
                        .verify_relative_identity(identity)
                        .map_err(CaptureAttemptError::Failed)
                },
            )
            .map_err(CaptureAttemptError::into_error)
        })
        .transpose()
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn capture_optional_jsonl_source_snapshot_for_private_read(
    path: &Path,
) -> Result<Option<JsonlSourceSnapshot>> {
    capture_optional_jsonl_source_snapshot(path)
}

#[cfg(windows)]
pub(crate) fn capture_optional_jsonl_source_snapshot(
    path: &Path,
) -> Result<Option<JsonlSourceSnapshot>> {
    open_optional_jsonl_source_nofollow(path)?
        .map(|opened| capture_opened_jsonl_source_snapshot(path, opened))
        .transpose()
}

/// Captures an optional immutable JSONL generation while cooperatively
/// enforcing an absolute observation deadline.
///
/// Regular-file reads and writes cannot be preempted portably once the kernel
/// has accepted them, so one individual filesystem call may finish after the
/// deadline. The capture checks the deadline before and after every bounded
/// chunk, throughout both hashes, and around identity verification; an
/// over-budget result is never returned as a successful snapshot.
#[cfg(unix)]
pub(crate) fn capture_optional_jsonl_source_snapshot_until(
    path: &Path,
    deadline: Instant,
) -> Result<Option<JsonlSourceSnapshot>> {
    capture_optional_jsonl_source_with_retry(path, Some(deadline))
}

/// See the Unix variant above.
#[cfg(windows)]
pub(crate) fn capture_optional_jsonl_source_snapshot_until(
    path: &Path,
    deadline: Instant,
) -> Result<Option<JsonlSourceSnapshot>> {
    ensure_jsonl_capture_deadline(Some(deadline))?;
    let opened = open_optional_jsonl_source_nofollow(path)?;
    ensure_jsonl_capture_deadline(Some(deadline))?;
    opened
        .map(|opened| capture_opened_jsonl_source_snapshot_until(path, opened, deadline))
        .transpose()
}

/// Other native builds fail closed until they have an equivalent
/// reparse-point-resistant stable-handle implementation.
#[cfg(not(any(unix, windows)))]
pub(crate) fn capture_jsonl_source_snapshot(_path: &Path) -> Result<JsonlSourceSnapshot> {
    Err(BeadsError::Config(
        "Immutable JSONL source capture is unavailable on this platform; refusing to read or mutate SQLite without stable file identity"
            .to_string(),
    ))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn capture_optional_jsonl_source_snapshot(
    _path: &Path,
) -> Result<Option<JsonlSourceSnapshot>> {
    Err(BeadsError::Config(
        "Immutable JSONL source capture is unavailable on this platform; refusing to read or mutate SQLite without stable file identity"
            .to_string(),
    ))
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn capture_optional_jsonl_source_snapshot_until(
    _path: &Path,
    _deadline: Instant,
) -> Result<Option<JsonlSourceSnapshot>> {
    Err(BeadsError::Config(
        "Immutable JSONL source capture is unavailable on this platform; refusing to read or mutate SQLite without stable file identity"
            .to_string(),
    ))
}

/// Validate metadata on an already-opened file descriptor.
///
/// Pre-open path checks (`validate_sync_path`) race against the filesystem:
/// between validation and `File::open` a same-user attacker could swap the
/// path to a symlink, device, or FIFO. This function closes that TOCTOU gap
/// by inspecting the fd-level metadata (`fstat`) of the already-opened file.
///
/// # Errors
///
/// Returns `BeadsError::Config` if the opened file is not a regular file.
pub fn validate_jsonl_fd_metadata(file: &File, path: &Path) -> Result<()> {
    regular_jsonl_fd_metadata(file, path).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A temp directory under the *canonical* system temp root.
    ///
    /// br hands sync canonical workspace paths, so the pinned no-follow
    /// JSONL traversal never meets a symlinked ancestor; on macOS the raw
    /// `TMPDIR` lives under `/var` -> `/private/var`, which would make these
    /// tests stricter than br itself.
    fn canonical_temp_dir() -> TempDir {
        let root = dunce::canonicalize(std::env::temp_dir()).expect("canonicalize temp root");
        TempDir::new_in(root).expect("create temp dir")
    }

    fn setup_test_beads_dir() -> (TempDir, PathBuf) {
        let temp = canonical_temp_dir();
        let beads_dir = temp.path().join(".beads");
        std::fs::create_dir_all(&beads_dir).expect("create beads dir");
        (temp, beads_dir)
    }

    /// #413: the shared comparison convention must treat one route as equal
    /// to itself (existing or not yet created) and must never merge two
    /// genuinely different routes, on every platform.
    #[test]
    fn authority_path_comparison_contract_holds_for_shared_and_distinct_routes() {
        let (temp, beads_dir) = setup_test_beads_dir();
        let target = beads_dir.join("issues.jsonl");
        std::fs::write(&target, b"{}\n").expect("write JSONL fixture");
        let sibling = beads_dir.join("other.jsonl");
        std::fs::write(&sibling, b"{}\n").expect("write sibling fixture");
        let missing = beads_dir.join("missing.jsonl");

        assert!(authority_paths_equivalent(&target, &target));
        assert!(authority_paths_equivalent(
            &missing,
            &beads_dir.join("missing.jsonl")
        ));
        assert!(
            !authority_paths_equivalent(&target, &sibling),
            "distinct existing routes must never compare equal"
        );
        assert!(
            !authority_paths_equivalent(&missing, &target),
            "a missing route must never match an existing sibling"
        );

        assert!(authority_path_within(&target, &beads_dir));
        assert!(authority_path_within(&missing, &beads_dir));
        let external = temp.path().join("elsewhere").join("issues.jsonl");
        assert!(
            !authority_path_within(&external, &beads_dir),
            "a genuinely external route must stay outside the beads directory"
        );
    }

    /// #413: on non-Windows targets the shared spelling is the identity, so
    /// every pre-existing byte-exact comparison stays byte-identical.
    #[cfg(not(windows))]
    #[test]
    fn comparable_authority_path_is_identity_off_windows() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let target = beads_dir.join("issues.jsonl");
        assert_eq!(comparable_authority_path(&target), target);
        assert_eq!(
            comparable_authority_path(Path::new("relative/route.jsonl")),
            Path::new("relative/route.jsonl")
        );
    }

    /// #413: a `fs::canonicalize` verbatim (`\\?\`) spelling and the plain
    /// pinned spelling of one Windows target must compare equal, for both an
    /// existing leaf and a not-yet-created one, while different targets keep
    /// failing the comparison.
    #[cfg(windows)]
    #[test]
    fn windows_verbatim_and_plain_spellings_of_one_route_are_equivalent() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let target = beads_dir.join("issues.jsonl");
        std::fs::write(&target, b"{}\n").expect("write JSONL fixture");
        let sibling = beads_dir.join("other.jsonl");
        std::fs::write(&sibling, b"{}\n").expect("write sibling fixture");

        let plain = dunce::canonicalize(&target).expect("dunce-canonicalize target");
        let verbatim = std::fs::canonicalize(&target).expect("std-canonicalize target");
        assert!(authority_paths_equivalent(&plain, &verbatim));
        assert!(authority_paths_equivalent(&target, &verbatim));
        assert!(
            !authority_paths_equivalent(&verbatim, &sibling),
            "a verbatim spelling must still refuse a genuinely different leaf"
        );

        let verbatim_parent = std::fs::canonicalize(&beads_dir).expect("std-canonicalize parent");
        let missing_plain = beads_dir.join("missing.jsonl");
        let missing_verbatim = verbatim_parent.join("missing.jsonl");
        assert!(authority_paths_equivalent(
            &missing_plain,
            &missing_verbatim
        ));
        assert!(!authority_paths_equivalent(
            &missing_verbatim,
            &beads_dir.join("different.jsonl")
        ));
    }

    /// #413: a verbatim child of a plain `.beads` directory is contained; a
    /// genuinely external verbatim path stays outside and is still refused by
    /// the sync-path boundary.
    #[cfg(windows)]
    #[test]
    fn windows_verbatim_child_of_plain_beads_dir_classifies_internal() {
        let (temp, beads_dir) = setup_test_beads_dir();
        let target = beads_dir.join("issues.jsonl");
        std::fs::write(&target, b"{}\n").expect("write JSONL fixture");
        let verbatim_child = std::fs::canonicalize(&target).expect("std-canonicalize target");
        assert!(authority_path_within(&verbatim_child, &beads_dir));
        validate_sync_path_with_external(&verbatim_child, &beads_dir, false)
            .expect("verbatim descendant of a plain beads dir must classify internal");

        let external_dir = temp.path().join("external");
        std::fs::create_dir_all(&external_dir).expect("create external dir");
        let external = external_dir.join("escape.jsonl");
        std::fs::write(&external, b"{}\n").expect("write external fixture");
        let verbatim_external = std::fs::canonicalize(&external).expect("canonicalize external");
        assert!(!authority_path_within(&verbatim_external, &beads_dir));
        validate_sync_path_with_external(&verbatim_external, &beads_dir, false)
            .expect_err("a genuinely external verbatim path must still be refused");
    }

    /// #413: the lexical verbatim strip is a pure spelling reduction — it
    /// never touches the filesystem and leaves non-verbatim and device
    /// prefixes alone.
    #[cfg(windows)]
    #[test]
    fn windows_strip_verbatim_prefix_is_lexical_only() {
        assert_eq!(
            strip_verbatim_prefix_lexically(Path::new(r"\\?\C:\does\not\exist.jsonl")),
            Path::new(r"C:\does\not\exist.jsonl")
        );
        assert_eq!(
            strip_verbatim_prefix_lexically(Path::new(r"\\?\UNC\server\share\x.jsonl")),
            Path::new(r"\\server\share\x.jsonl")
        );
        assert_eq!(
            strip_verbatim_prefix_lexically(Path::new(r"C:\plain\route.jsonl")),
            Path::new(r"C:\plain\route.jsonl")
        );
        assert_eq!(
            strip_verbatim_prefix_lexically(Path::new(r"\\.\PIPE\name")),
            Path::new(r"\\.\PIPE\name")
        );
    }

    /// #462: a verbatim (`\\?\`) member of a plain directory — the shape
    /// `dunce::canonicalize` produces once a long `.beads/` path crosses
    /// `MAX_PATH` — is still inside that directory, in either spelling
    /// combination, while genuinely external routes stay outside.
    #[cfg(windows)]
    #[test]
    fn windows_path_within_ignores_verbatim_prefix_on_either_side() {
        let plain_dir = Path::new(r"C:\repo\.beads");
        let verbatim_dir = Path::new(r"\\?\C:\repo\.beads");
        let plain_member = Path::new(r"C:\repo\.beads\issues.jsonl");
        let verbatim_member = Path::new(r"\\?\C:\repo\.beads\issues.jsonl");

        assert!(path_within(verbatim_member, plain_dir));
        assert!(path_within(plain_member, verbatim_dir));
        assert!(path_within(verbatim_member, verbatim_dir));
        assert!(path_within(plain_member, plain_dir));
        assert!(path_within(plain_dir, plain_dir));

        assert!(!path_within(
            Path::new(r"\\?\C:\repo\.beads2\x.jsonl"),
            plain_dir
        ));
        assert!(!path_within(
            Path::new(r"C:\elsewhere\issues.jsonl"),
            verbatim_dir
        ));
        assert!(!path_within(
            Path::new(r"\\?\UNC\server\share\issues.jsonl"),
            plain_dir
        ));
    }

    /// Off Windows there is no verbatim spelling, so `path_within` is exactly
    /// `Path::starts_with`.
    #[cfg(not(windows))]
    #[test]
    fn path_within_matches_starts_with_off_windows() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let member = beads_dir.join("issues.jsonl");
        assert!(path_within(&member, &beads_dir));
        assert!(path_within(&beads_dir, &beads_dir));
        assert!(!path_within(&beads_dir, &member));
        assert!(!path_within(
            Path::new("/definitely/elsewhere.jsonl"),
            &beads_dir
        ));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn deadline_aware_snapshot_matches_the_unbounded_capture() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        std::fs::write(&path, b"  {\"id\":\"br-a\"}  \n\n{\"id\":\"br-b\"}\n")
            .expect("write JSONL fixture");

        let ordinary = capture_optional_jsonl_source_snapshot(&path)
            .expect("capture ordinary snapshot")
            .expect("ordinary source should be present");
        let bounded = capture_optional_jsonl_source_snapshot_until(
            &path,
            Instant::now() + std::time::Duration::from_secs(5),
        )
        .expect("capture deadline-aware snapshot")
        .expect("deadline-aware source should be present");

        assert_eq!(bounded.size(), ordinary.size());
        assert_eq!(bounded.raw_sha256(), ordinary.raw_sha256());
        assert_eq!(bounded.content_sha256(), ordinary.content_sha256());
        assert_eq!(bounded.identity(), ordinary.identity());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn deadline_aware_snapshot_refuses_expired_and_overrun_reads() {
        use std::io::Read;

        struct SlowReader;
        impl Read for SlowReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(std::time::Duration::from_millis(5));
                buffer[0] = b'x';
                Ok(1)
            }
        }

        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        std::fs::write(&path, b"{\"id\":\"br-timeout\"}\n").expect("write JSONL fixture");

        let expired = capture_optional_jsonl_source_snapshot_until(&path, Instant::now())
            .expect_err("an expired observation deadline must fail");
        assert!(
            matches!(
                expired,
                BeadsError::Io(ref error) if error.kind() == std::io::ErrorKind::TimedOut
            ),
            "unexpected expired-deadline error: {expired}"
        );

        let mut reader = DeadlineReader {
            inner: SlowReader,
            deadline: Some(Instant::now() + std::time::Duration::from_millis(1)),
        };
        let error = reader
            .read(&mut [0_u8; 1])
            .expect_err("a read that crosses the deadline must not be accepted");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn test_allowed_jsonl_file() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        std::fs::write(&path, "{}").expect("write");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(result.is_allowed(), "JSONL files should be allowed");
    }

    #[test]
    fn test_allowed_db_file() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("beads.db");
        std::fs::write(&path, "").expect("write");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(result.is_allowed(), "DB files should be allowed");
    }

    #[test]
    fn test_allowed_db_wal_file() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("beads.db-wal");
        std::fs::write(&path, "").expect("write");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(result.is_allowed(), "DB-WAL files should be allowed");
    }

    #[test]
    fn test_allowed_db_journal_file() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("beads.db-journal");
        std::fs::write(&path, "").expect("write");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(result.is_allowed(), "DB journal files should be allowed");
    }

    #[test]
    fn test_allowed_manifest_file() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join(".manifest.json");
        std::fs::write(&path, "{}").expect("write");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(result.is_allowed(), "Manifest files should be allowed");
    }

    #[test]
    fn test_allowed_normalized_internal_path_with_parent_component() {
        let (temp, beads_dir) = setup_test_beads_dir();
        let subdir = temp.path().join("subdir");
        std::fs::create_dir_all(&subdir).expect("create subdir");
        std::fs::write(beads_dir.join("issues.jsonl"), "{}").expect("write issues.jsonl");

        let path = subdir.join("..").join(".beads").join("issues.jsonl");
        let result = validate_sync_path(&path, &beads_dir);
        assert!(
            result.is_allowed(),
            "Normalized in-tree paths should be allowed"
        );
    }

    #[test]
    fn test_allowed_metadata_file() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("metadata.json");
        std::fs::write(&path, "{}").expect("write");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(result.is_allowed(), "Metadata files should be allowed");
    }

    #[test]
    fn test_allowed_temp_file() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl.tmp");
        std::fs::write(&path, "").expect("write");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(result.is_allowed(), "Temp JSONL files should be allowed");
    }

    #[test]
    fn test_allowed_pid_scoped_temp_file() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl.12345.tmp");
        std::fs::write(&path, "").expect("write");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(
            result.is_allowed(),
            "PID-scoped temp JSONL files should be allowed"
        );
    }

    #[test]
    fn test_jsonl_staging_suffix_requires_canonical_bounded_numbers() {
        for suffix in [
            ".br-stage.1.0.tmp",
            ".br-stage.123.64.tmp",
            ".br-stage.4294967295.4294967295.tmp",
        ] {
            assert!(is_jsonl_staging_suffix(suffix), "rejected {suffix:?}");
        }

        for suffix in [
            "",
            ".br-stage.1.tmp",
            ".br-stage.0.0.tmp",
            ".br-stage.01.0.tmp",
            ".br-stage.1.00.tmp",
            ".br-stage.+1.0.tmp",
            ".br-stage.-1.0.tmp",
            ".br-stage.1.+0.tmp",
            ".br-stage.1.-1.tmp",
            ".br-stage..0.tmp",
            ".br-stage.1..tmp",
            ".br-stage.1.0.1.tmp",
            ".br-stage.4294967296.0.tmp",
            ".br-stage.1.4294967296.tmp",
            ".br-stage.١.0.tmp",
            ".br-stage.1. 0.tmp",
            ".br-stage.1.0.tmp\n",
            ".br-stage.1.0.TMP",
            ".br-stage.1.0.tmp.bak",
            ".br-stage.1.0.tmp/child",
            "prefix.br-stage.1.0.tmp",
        ] {
            assert!(!is_jsonl_staging_suffix(suffix), "accepted {suffix:?}");
        }
    }

    #[test]
    fn test_allowed_jsonl_staging_temp_file() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        for target_name in ["issues.jsonl", "beads.base.jsonl", "custom.export.jsonl"] {
            let target = beads_dir.join(target_name);
            let staged = beads_dir.join(format!("{target_name}.br-stage.123.0.tmp"));
            let result = validate_temp_file_path(&staged, &target, &beads_dir, false);
            assert!(
                result.is_ok(),
                "disposable staging name for {target_name} was rejected: {result:?}"
            );
        }
    }

    #[test]
    fn test_staging_allowlist_requires_nonempty_jsonl_target() {
        for name in [
            ".jsonl.br-stage.1.0.tmp",
            "issues.txt.br-stage.1.0.tmp",
            "issues.br-stage.1.0.tmp",
            "issues.jsonl.bak.br-stage.1.0.tmp",
            "issues.jsonl.br-stage.0.0.tmp",
            "issues.jsonl.br-stage.1.00.tmp",
            "issues.jsonl.br-stage.1.4294967296.tmp",
        ] {
            assert!(
                matches!(
                    validate_extension_and_name(Path::new(name)),
                    PathValidation::DisallowedExtension { .. }
                ),
                "staging allowlist accepted {name:?}"
            );
        }
    }

    #[test]
    fn test_jsonl_staging_names_preserve_path_confinement() {
        let (temp, beads_dir) = setup_test_beads_dir();
        let external = temp.path().join("external");
        let git_dir = temp.path().join(".git");
        std::fs::create_dir(&external).unwrap();
        std::fs::create_dir(&git_dir).unwrap();
        let external_target = external.join("issues.jsonl");
        let external_stage = external.join("issues.jsonl.br-stage.123.0.tmp");
        assert!(
            validate_temp_file_path(&external_stage, &external_target, &beads_dir, false).is_err()
        );
        assert!(
            validate_temp_file_path(&external_stage, &external_target, &beads_dir, true).is_ok()
        );
        assert!(
            validate_temp_file_path(
                &git_dir.join("issues.jsonl.br-stage.123.0.tmp"),
                &git_dir.join("issues.jsonl"),
                &beads_dir,
                true,
            )
            .is_err()
        );
    }

    #[test]
    fn test_rejected_outside_beads_dir() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let outside_path = beads_dir.parent().unwrap().join("outside.jsonl");
        std::fs::write(&outside_path, "").expect("write");

        let result = validate_sync_path(&outside_path, &beads_dir);
        assert!(
            matches!(result, PathValidation::OutsideBeadsDir { .. }),
            "Files outside beads dir should be rejected"
        );
    }

    #[test]
    fn test_rejected_traversal() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let traversal_path = beads_dir.join("../../../etc/passwd");

        let result = validate_sync_path(&traversal_path, &beads_dir);
        assert!(
            matches!(result, PathValidation::TraversalAttempt { .. }),
            "Traversal attempts should be rejected"
        );
    }

    #[test]
    fn test_rejected_disallowed_extension() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("config.yaml");
        std::fs::write(&path, "").expect("write");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(
            matches!(result, PathValidation::DisallowedExtension { .. }),
            "Disallowed extensions should be rejected"
        );
    }

    #[test]
    fn test_rejected_source_file() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("main.rs");
        std::fs::write(&path, "").expect("write");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(
            matches!(result, PathValidation::DisallowedExtension { .. }),
            "Source files should be rejected"
        );
    }

    #[test]
    fn test_rejected_directory_named_like_jsonl() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        std::fs::create_dir_all(&path).expect("create directory");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(
            matches!(result, PathValidation::NonRegularFile { .. }),
            "Directories named like JSONL files should be rejected"
        );
    }

    #[test]
    fn test_rejected_absolute_path_outside() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = PathBuf::from("/etc/passwd");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(
            !result.is_allowed(),
            "Absolute paths outside beads dir should be rejected"
        );
    }

    #[test]
    fn test_rejected_git_path_component() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join(".git").join("config");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(
            matches!(result, PathValidation::GitPathAttempt { .. }),
            ".git paths should be rejected"
        );
    }

    #[test]
    fn test_new_file_in_beads_dir() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        // File doesn't exist yet but is in beads_dir with allowed extension
        let path = beads_dir.join("new.jsonl");

        let result = validate_sync_path(&path, &beads_dir);
        assert!(
            result.is_allowed(),
            "New JSONL files in beads dir should be allowed"
        );
    }

    #[test]
    fn test_require_valid_sync_path_ok() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        std::fs::write(&path, "").expect("write");

        let result = require_valid_sync_path(&path, &beads_dir);
        assert!(result.is_ok(), "Valid paths should return Ok");
    }

    #[test]
    fn test_require_valid_sync_path_error() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("../../../etc/passwd");

        let result = require_valid_sync_path(&path, &beads_dir);
        assert!(result.is_err(), "Invalid paths should return Err");
        assert!(result.unwrap_err().to_string().contains("traversal"));
    }

    #[test]
    fn test_is_sync_path_allowed_quick_check() {
        let (_temp, beads_dir) = setup_test_beads_dir();

        assert!(is_sync_path_allowed(
            &beads_dir.join("issues.jsonl"),
            &beads_dir
        ));
        assert!(!is_sync_path_allowed(
            &beads_dir.join("../evil.jsonl"),
            &beads_dir
        ));
    }

    #[test]
    fn test_is_sync_path_allowed_accepts_normalized_internal_path() {
        let (temp, beads_dir) = setup_test_beads_dir();
        let subdir = temp.path().join("subdir");
        std::fs::create_dir_all(&subdir).expect("create subdir");

        assert!(is_sync_path_allowed(
            &subdir.join("..").join(".beads").join("issues.jsonl"),
            &beads_dir
        ));
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_escape_rejected() {
        use std::os::unix::fs::symlink;

        let temp = canonical_temp_dir();
        let beads_dir = temp.path().join(".beads");
        std::fs::create_dir_all(&beads_dir).expect("create beads dir");

        // Create a target outside beads dir
        let outside_target = temp.path().join("secret.txt");
        std::fs::write(&outside_target, "secret data").expect("write");

        // Create symlink inside beads dir pointing outside
        let symlink_path = beads_dir.join("evil.jsonl");
        symlink(&outside_target, &symlink_path).expect("create symlink");

        let result = validate_sync_path(&symlink_path, &beads_dir);
        assert!(
            matches!(result, PathValidation::SymlinkEscape { .. }),
            "Symlinks escaping beads dir should be rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_relative_internal_symlink_is_not_misclassified_as_escape() {
        use std::os::unix::fs::symlink;

        let (_temp, beads_dir) = setup_test_beads_dir();
        let target_path = beads_dir.join("actual.jsonl");
        std::fs::write(&target_path, "{}\n").expect("write target");
        let symlink_path = beads_dir.join("linked.jsonl");
        symlink("actual.jsonl", &symlink_path).expect("create relative symlink");

        let result = validate_sync_path(&symlink_path, &beads_dir);

        assert!(
            matches!(result, PathValidation::NonRegularFile { .. }),
            "internal relative symlink should be rejected as non-regular, not as an escape: {result:?}"
        );
    }

    /// beads_rust-rr1s: a symlinked ancestor *above* the workspace (macOS
    /// `/var` -> `/private/var`, `/tmp` -> `/private/tmp`) re-roots the
    /// candidate inside the canonical beads directory and must be allowed,
    /// while a symlinked ancestor that carries the candidate elsewhere stays
    /// rejected.
    #[cfg(unix)]
    #[test]
    fn test_symlinked_ancestor_above_workspace_is_not_an_escape() {
        use std::os::unix::fs::symlink;

        let temp = canonical_temp_dir();
        let real_root = temp.path().join("real");
        let real_beads = real_root.join(".beads");
        std::fs::create_dir_all(&real_beads).expect("create real beads dir");
        std::fs::write(real_beads.join("issues.jsonl"), "{}\n").expect("write jsonl");
        let link_root = temp.path().join("link");
        symlink(&real_root, &link_root).expect("symlink workspace root");

        let linked_beads = link_root.join(".beads");
        let result = validate_sync_path(&linked_beads.join("issues.jsonl"), &linked_beads);
        assert!(
            result.is_allowed(),
            "a workspace reached through a symlinked ancestor must validate: {result:?}"
        );
        let new_file = validate_sync_path(&linked_beads.join("fresh.jsonl"), &linked_beads);
        assert!(
            new_file.is_allowed(),
            "a not-yet-created file under the symlinked workspace must validate: {new_file:?}"
        );

        let elsewhere = temp.path().join("elsewhere");
        std::fs::create_dir_all(elsewhere.join(".beads")).expect("create elsewhere");
        let stray_link = temp.path().join("stray");
        symlink(&elsewhere, &stray_link).expect("symlink elsewhere");
        let stray =
            validate_sync_path(&stray_link.join(".beads").join("issues.jsonl"), &real_beads);
        assert!(
            !stray.is_allowed(),
            "a symlinked ancestor leading outside the beads dir must still be rejected: {stray:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_validate_no_git_path_rejects_symlinked_git_parent() {
        use std::os::unix::fs::symlink;

        let temp = canonical_temp_dir();
        let git_dir = temp.path().join(".git");
        std::fs::create_dir_all(&git_dir).expect("create .git dir");

        let symlink_parent = temp.path().join("gitlink");
        symlink(&git_dir, &symlink_parent).expect("create git symlink");

        let candidate = symlink_parent.join("issues.jsonl");
        let result = validate_no_git_path(&candidate);
        assert!(
            matches!(result, PathValidation::GitPathAttempt { .. }),
            "Symlinked parents targeting .git should be rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_validate_no_git_path_rejects_missing_descendant_under_symlinked_git_parent() {
        use std::os::unix::fs::symlink;

        let temp = canonical_temp_dir();
        let git_dir = temp.path().join(".git");
        std::fs::create_dir_all(&git_dir).expect("create .git dir");

        let symlink_parent = temp.path().join("gitlink");
        symlink(&git_dir, &symlink_parent).expect("create git symlink");

        let candidate = symlink_parent.join("missing").join("issues.jsonl");
        let result = validate_no_git_path(&candidate);
        assert!(
            matches!(result, PathValidation::GitPathAttempt { .. }),
            "Missing descendants under symlinked .git parents should be rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_validate_sync_path_with_external_rejects_missing_descendant_under_symlinked_git_parent()
    {
        use std::os::unix::fs::symlink;

        let temp = canonical_temp_dir();
        let beads_dir = temp.path().join(".beads");
        let git_dir = temp.path().join(".git");
        std::fs::create_dir_all(&beads_dir).expect("create beads dir");
        std::fs::create_dir_all(&git_dir).expect("create .git dir");

        let symlink_parent = temp.path().join("gitlink");
        symlink(&git_dir, &symlink_parent).expect("create git symlink");

        let candidate = symlink_parent.join("missing").join("issues.jsonl");
        let result = validate_sync_path_with_external(&candidate, &beads_dir, true);
        assert!(
            result.is_err(),
            "External JSONL opt-in must not permit missing descendants under symlinked .git parents"
        );
        assert!(
            result.unwrap_err().to_string().contains("git"),
            "error should mention git path rejection"
        );
        assert!(
            !git_dir.join("missing").exists(),
            "validation must not create missing directories inside .git"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_validate_sync_path_with_external_rejects_symlinked_jsonl() {
        use std::os::unix::fs::symlink;

        let temp = canonical_temp_dir();
        let beads_dir = temp.path().join(".beads");
        std::fs::create_dir_all(&beads_dir).expect("create beads dir");

        let outside_target = temp.path().join("secret.txt");
        std::fs::write(&outside_target, "secret data").expect("write");

        let symlink_path = temp.path().join("outside.jsonl");
        symlink(&outside_target, &symlink_path).expect("create symlink");

        let result = validate_sync_path_with_external(&symlink_path, &beads_dir, true);
        assert!(
            result.is_err(),
            "External symlinked JSONL paths should be rejected"
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("must not be a symlink"),
            "Error should explain why the external path was rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_validate_sync_path_with_external_keeps_internal_symlink_escape_checks() {
        use std::os::unix::fs::symlink;

        let (temp, beads_dir) = setup_test_beads_dir();
        let outside_dir = temp.path().join("outside");
        std::fs::create_dir_all(&outside_dir).expect("create outside dir");
        let symlink_parent = beads_dir.join("linked");
        symlink(&outside_dir, &symlink_parent).expect("create symlinked parent");

        let path = symlink_parent.join("issues.jsonl");
        let result = validate_sync_path_with_external(&path, &beads_dir, true);

        assert!(
            result.is_err(),
            "Internal-looking paths must not bypass .beads symlink-escape checks"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_validate_sync_path_rejects_missing_descendant_under_symlinked_parent() {
        use std::os::unix::fs::symlink;

        let (temp, beads_dir) = setup_test_beads_dir();
        let outside_dir = temp.path().join("outside");
        std::fs::create_dir_all(&outside_dir).expect("create outside dir");
        let symlink_parent = beads_dir.join("linked");
        symlink(&outside_dir, &symlink_parent).expect("create symlinked parent");

        let path = symlink_parent.join("nested").join("issues.jsonl");
        let result = validate_sync_path(&path, &beads_dir);

        assert!(
            matches!(result, PathValidation::SymlinkEscape { .. }),
            "Missing descendants below an escaping symlink parent must be rejected"
        );
        assert!(
            !outside_dir.join("nested").exists(),
            "validation must not create external parent directories"
        );
    }

    #[test]
    fn test_validation_logs_rejection() {
        // This test verifies the logging behavior by checking the return value
        // which includes the reason that would be logged
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("../../../etc/passwd");

        let result = validate_sync_path(&path, &beads_dir);
        let reason = result.rejection_reason();
        assert!(reason.is_some(), "Rejected paths should have a reason");
        assert!(
            reason.unwrap().contains("traversal"),
            "Reason should mention traversal"
        );
    }

    #[test]
    fn test_safe_overwrite_blocks_external_without_flag() {
        let (temp, beads_dir) = setup_test_beads_dir();
        let path = temp.path().join("outside.jsonl");

        let result = require_safe_sync_overwrite_path(&path, &beads_dir, false, "overwrite");
        assert!(
            result.is_err(),
            "External overwrite should be rejected without flag"
        );
    }

    #[test]
    fn test_safe_overwrite_allows_external_jsonl_with_flag() {
        let (temp, beads_dir) = setup_test_beads_dir();
        let path = temp.path().join("outside.jsonl");

        let result = require_safe_sync_overwrite_path(&path, &beads_dir, true, "overwrite");
        assert!(
            result.is_ok(),
            "External JSONL overwrite should be allowed with flag"
        );
    }

    #[test]
    fn test_safe_overwrite_rejects_external_non_jsonl() {
        let (temp, beads_dir) = setup_test_beads_dir();
        let path = temp.path().join("outside.txt");

        let result = require_safe_sync_overwrite_path(&path, &beads_dir, true, "overwrite");
        assert!(
            result.is_err(),
            "External non-JSONL overwrite should be rejected"
        );
    }

    #[test]
    fn test_safe_overwrite_rejects_external_directory_named_jsonl() {
        let (temp, beads_dir) = setup_test_beads_dir();
        let path = temp.path().join("outside.jsonl");
        std::fs::create_dir_all(&path).expect("create directory");

        let result = require_safe_sync_overwrite_path(&path, &beads_dir, true, "overwrite");
        assert!(
            result.is_err(),
            "External directories should be rejected even if they look like JSONL files"
        );
    }

    #[test]
    fn test_safe_overwrite_allows_manifest_inside_beads() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join(".manifest.json");

        let result = require_safe_sync_overwrite_path(&path, &beads_dir, true, "overwrite");
        assert!(
            result.is_ok(),
            "Manifest overwrite should be allowed inside .beads"
        );
    }

    // =========================================================================
    // Tests for validate_temp_file_path (PC-4 safety invariant)
    // =========================================================================

    #[test]
    fn test_temp_file_valid_same_directory() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let target = beads_dir.join("issues.jsonl");
        let temp = beads_dir.join("issues.jsonl.tmp");

        let result = validate_temp_file_path(&temp, &target, &beads_dir, false);
        assert!(
            result.is_ok(),
            "Temp file in same directory with .tmp extension should be valid"
        );
    }

    #[test]
    fn test_temp_file_valid_same_directory_with_pid_scoped_name() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let target = beads_dir.join("issues.jsonl");
        let temp = beads_dir.join("issues.jsonl.12345.tmp");

        let result = validate_temp_file_path(&temp, &target, &beads_dir, false);
        assert!(
            result.is_ok(),
            "PID-scoped temp file in same directory should be valid"
        );
    }

    #[test]
    fn test_temp_file_rejects_different_directory() {
        let (temp_dir, beads_dir) = setup_test_beads_dir();
        let target = beads_dir.join("issues.jsonl");
        let temp = temp_dir.path().join("issues.jsonl.tmp"); // Parent dir, not beads_dir

        let result = validate_temp_file_path(&temp, &target, &beads_dir, false);
        assert!(
            result.is_err(),
            "Temp file in different directory should be rejected (PC-4)"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("same directory") || err.contains("PC-4"),
            "Error should mention same directory requirement: {err}"
        );
    }

    #[test]
    fn test_temp_file_rejects_missing_tmp_extension() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let target = beads_dir.join("issues.jsonl");
        let temp = beads_dir.join("issues.jsonl.bak"); // Wrong extension

        let result = validate_temp_file_path(&temp, &target, &beads_dir, false);
        assert!(
            result.is_err(),
            "Temp file without .tmp extension should be rejected"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains(".tmp"),
            "Error should mention .tmp extension requirement: {err}"
        );
    }

    #[test]
    fn test_temp_file_rejects_git_path() {
        let (temp_dir, beads_dir) = setup_test_beads_dir();
        let git_dir = temp_dir.path().join(".git");
        std::fs::create_dir_all(&git_dir).expect("create .git dir");
        let target = git_dir.join("config");
        let temp = git_dir.join("config.tmp");

        let result = validate_temp_file_path(&temp, &target, &beads_dir, true);
        assert!(
            result.is_err(),
            "Temp file in .git directory should always be rejected"
        );
    }

    #[test]
    fn test_temp_file_allows_external_with_flag() {
        let (temp_dir, beads_dir) = setup_test_beads_dir();
        let external_dir = temp_dir.path().join("external");
        std::fs::create_dir_all(&external_dir).expect("create external dir");
        let target = external_dir.join("issues.jsonl");
        let temp = external_dir.join("issues.jsonl.tmp");

        let result = validate_temp_file_path(&temp, &target, &beads_dir, true);
        assert!(
            result.is_ok(),
            "External temp file should be allowed when allow_external is true"
        );
    }

    #[test]
    fn test_temp_file_rejects_external_without_flag() {
        let (temp_dir, beads_dir) = setup_test_beads_dir();
        let external_dir = temp_dir.path().join("external");
        std::fs::create_dir_all(&external_dir).expect("create external dir");
        let target = external_dir.join("issues.jsonl");
        let temp = external_dir.join("issues.jsonl.tmp");

        let result = validate_temp_file_path(&temp, &target, &beads_dir, false);
        assert!(
            result.is_err(),
            "External temp file should be rejected when allow_external is false"
        );
    }

    #[test]
    fn test_temp_file_nested_beads_subdir() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let subdir = beads_dir.join("history");
        std::fs::create_dir_all(&subdir).expect("create history subdir");
        let target = subdir.join("backup.jsonl");
        let temp = subdir.join("backup.jsonl.tmp");

        let result = validate_temp_file_path(&temp, &target, &beads_dir, false);
        assert!(
            result.is_ok(),
            "Temp file in nested .beads subdir should be valid"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_temp_file_rejects_existing_symlink() {
        use std::os::unix::fs::symlink;

        let (temp_dir, beads_dir) = setup_test_beads_dir();
        let external_dir = temp_dir.path().join("external");
        std::fs::create_dir_all(&external_dir).expect("create external dir");
        let target = beads_dir.join("issues.jsonl");
        let temp = beads_dir.join("issues.jsonl.tmp");
        symlink(external_dir.join("capture.jsonl"), &temp).expect("create symlink");

        let result = validate_temp_file_path(&temp, &target, &beads_dir, false);
        assert!(
            result.is_err(),
            "Existing symlink temp paths should be rejected"
        );
    }

    #[test]
    fn test_validate_jsonl_fd_metadata_accepts_regular_file() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        std::fs::write(&path, "{}\n").expect("write");

        let file = File::open(&path).expect("open");
        assert!(
            validate_jsonl_fd_metadata(&file, &path).is_ok(),
            "regular file fd should pass metadata validation"
        );
    }

    #[test]
    fn test_validate_jsonl_fd_metadata_rejects_directory_fd() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let dir_path = beads_dir.join("subdir");
        std::fs::create_dir(&dir_path).expect("create dir");

        let file = File::open(&dir_path).expect("open directory");
        let result = validate_jsonl_fd_metadata(&file, &dir_path);
        assert!(
            result.is_err(),
            "directory fd should fail metadata validation"
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("not a regular file"),
            "error should mention regular file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_jsonl_source_nofollow_accepts_regular_file() {
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;

        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        std::fs::write(&path, "{\"id\":\"br-test\"}\n").expect("write JSONL source");

        let opened = open_jsonl_source_nofollow(&path).expect("securely open regular JSONL");
        let metadata = opened
            .as_file()
            .metadata()
            .expect("read opened fd metadata");
        assert_eq!(opened.identity().device_id(), metadata.dev());
        assert_eq!(opened.identity().inode(), metadata.ino());

        let mut contents = String::new();
        opened
            .into_file()
            .read_to_string(&mut contents)
            .expect("read securely opened JSONL");
        assert_eq!(contents, "{\"id\":\"br-test\"}\n");
    }

    #[cfg(unix)]
    #[test]
    fn open_jsonl_source_nofollow_rejects_directory() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("directory.jsonl");
        std::fs::create_dir(&path).expect("create directory");

        let error =
            open_jsonl_source_nofollow(&path).expect_err("directory must not open as JSONL");
        assert!(
            error.to_string().contains("not a regular file"),
            "error should identify the regular-file requirement: {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_jsonl_source_nofollow_rejects_leaf_symlink_without_mutating_target() {
        use std::os::unix::fs::symlink;

        let (temp, beads_dir) = setup_test_beads_dir();
        let target = temp.path().join("target.jsonl");
        let target_contents = b"{\"protected\":true}\n";
        std::fs::write(&target, target_contents).expect("write symlink target");
        let path = beads_dir.join("issues.jsonl");
        symlink(&target, &path).expect("create leaf symlink");

        let error = open_jsonl_source_nofollow(&path).expect_err("leaf symlink must be rejected");
        assert!(
            error.to_string().contains("source leaf")
                && error.to_string().contains("must not be a symlink"),
            "error should identify the leaf symlink: {error}"
        );
        assert_eq!(
            std::fs::read(&target).expect("read symlink target after rejection"),
            target_contents,
            "rejecting a source symlink must not mutate its target"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_jsonl_source_nofollow_rejects_parent_symlink_escape() {
        use std::os::unix::fs::symlink;

        let (temp, beads_dir) = setup_test_beads_dir();
        let outside = temp.path().join("outside");
        std::fs::create_dir(&outside).expect("create outside directory");
        std::fs::write(outside.join("issues.jsonl"), "{}\n").expect("write outside JSONL");

        let linked_parent = beads_dir.join("linked");
        symlink(&outside, &linked_parent).expect("create escaping parent symlink");
        let path = linked_parent.join("issues.jsonl");

        let error = open_jsonl_source_nofollow(&path)
            .expect_err("source below a symlinked parent must be rejected");
        assert!(
            error.to_string().contains("parent component")
                && error.to_string().contains("must not be a symlink"),
            "error should identify the parent symlink: {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_jsonl_source_nofollow_rejects_path_replacement_before_identity_recheck() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        let replacement = beads_dir.join("replacement.jsonl");
        let displaced = beads_dir.join("displaced.jsonl");
        std::fs::write(&path, "{\"source\":\"original\"}\n").expect("write original source");
        std::fs::write(&replacement, "{\"source\":\"replacement\"}\n")
            .expect("write replacement source");

        let error = open_jsonl_source_nofollow_impl(&path, || {
            std::fs::rename(&path, &displaced)?;
            std::fs::rename(&replacement, &path)
        })
        .expect_err("path replacement must fail identity verification");

        assert!(
            error
                .to_string()
                .contains("changed between secure open and identity verification"),
            "error should identify the fd/path identity mismatch: {error}"
        );
        assert_eq!(
            std::fs::read_to_string(&displaced).expect("read displaced original"),
            "{\"source\":\"original\"}\n"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read installed replacement"),
            "{\"source\":\"replacement\"}\n"
        );
    }

    #[cfg(unix)]
    fn snapshot_text(snapshot: &JsonlSourceSnapshot) -> String {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut snapshot.reader(), &mut text)
            .expect("read captured snapshot");
        text
    }

    /// GitHub #578: writers publish issues.jsonl by renaming a complete file
    /// over it, and a reader holds no lock against them. A capture that such
    /// a replacement interrupts starts over and returns the new generation
    /// instead of failing with SYNC_CONFLICT.
    #[cfg(unix)]
    #[test]
    fn capture_retries_after_an_atomic_replacement_during_the_read() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        let staged = beads_dir.join("issues.jsonl.tmp");
        std::fs::write(&path, "{\"generation\":1}\n").expect("write first generation");

        let mut attempts = 0;
        let snapshot = capture_optional_jsonl_source_with_retry_impl(&path, None, || {
            attempts += 1;
            if attempts == 1 {
                std::fs::write(&staged, "{\"generation\":2}\n")?;
                std::fs::rename(&staged, &path)?;
            }
            Ok(())
        })
        .expect("an atomic replacement during the read is retried")
        .expect("the source exists");

        assert_eq!(attempts, 2, "one interrupted attempt and one retry");
        assert_eq!(snapshot_text(&snapshot), "{\"generation\":2}\n");
        assert_eq!(
            snapshot.identity(),
            jsonl_file_identity(&std::fs::symlink_metadata(&path).expect("stat source")),
            "the snapshot is the generation the path names"
        );
    }

    /// GitHub #578: the retry is bounded. A source replaced during every
    /// attempt is still refused rather than captured from a stale file.
    #[cfg(unix)]
    #[test]
    fn capture_refuses_a_source_replaced_during_every_attempt() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        let staged = beads_dir.join("issues.jsonl.tmp");
        std::fs::write(&path, "{\"generation\":0}\n").expect("write first generation");

        let mut attempts = 0_u32;
        let error = capture_optional_jsonl_source_with_retry_impl(&path, None, || {
            attempts += 1;
            std::fs::write(&staged, format!("{{\"generation\":{attempts}}}\n"))?;
            std::fs::rename(&staged, &path)
        })
        .expect_err("a source replaced during every attempt cannot be captured");

        assert_eq!(attempts, JSONL_CAPTURE_MAX_ATTEMPTS);
        assert!(
            matches!(
                error,
                BeadsError::JsonlSourceUnstable { attempts, .. }
                    if attempts == JSONL_CAPTURE_MAX_ATTEMPTS
            ),
            "unexpected error: {error}"
        );
        let structured = crate::error::StructuredError::from_error(&error);
        assert_eq!(structured.code, crate::error::ErrorCode::SyncConflict);
        assert!(
            structured.retryable,
            "no partial copy was used and nothing was written, so the caller can retry"
        );
    }

    /// A failure other than a concurrent change is reported at once.
    #[cfg(unix)]
    #[test]
    fn capture_does_not_retry_a_failure_that_is_not_a_change() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        std::fs::write(&path, "{\"generation\":1}\n").expect("write source");

        let mut attempts = 0;
        let error = capture_optional_jsonl_source_with_retry_impl(&path, None, || {
            attempts += 1;
            Err(std::io::Error::other("injected read failure"))
        })
        .expect_err("the injected failure is reported");

        assert_eq!(attempts, 1);
        assert!(
            error.to_string().contains("injected read failure"),
            "unexpected error: {error}"
        );
    }

    /// GitHub #578: `git checkout` replaces a file by unlinking it and
    /// creating the new one only after inflating its blob, so a retry can
    /// find no file at the path. A capture that already found the source must
    /// keep retrying until the new generation appears, never report the source
    /// missing: a `--no-db` read would answer with an empty issue list.
    #[cfg(unix)]
    #[test]
    fn capture_never_reports_a_source_it_found_as_missing() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        std::fs::write(&path, "{\"generation\":2}\n").expect("write new generation");
        let replaced = || CaptureAttemptError::Changed(jsonl_source_identity_changed(&path));

        // A replacement, then the gap between unlink and create, then the new
        // file.
        let mut attempts = 0;
        let snapshot = capture_with_retry(&path, None, || {
            attempts += 1;
            match attempts {
                1 => Err(replaced()),
                2 => Ok(None),
                _ => capture_optional_jsonl_source_attempt(&path, None, &mut || Ok(())),
            }
        })
        .expect("the new generation is captured")
        .expect("a source this capture found is never reported missing");
        assert_eq!(attempts, 3);
        assert_eq!(snapshot_text(&snapshot), "{\"generation\":2}\n");

        // A source that stays missing after it changed is a conflict.
        let mut attempts = 0_u32;
        let error = capture_with_retry(&path, None, || {
            attempts += 1;
            if attempts == 1 {
                Err(replaced())
            } else {
                Ok(None)
            }
        })
        .expect_err("a source that vanished during capture is not reported missing");
        assert_eq!(attempts, JSONL_CAPTURE_MAX_ATTEMPTS);
        assert!(
            matches!(error, BeadsError::JsonlSourceUnstable { .. }),
            "unexpected error: {error}"
        );

        // A path that names no file on the first attempt is still absent.
        let absent = beads_dir.join("absent.jsonl");
        assert!(
            capture_optional_jsonl_source_with_retry(&absent, None)
                .expect("an absent source is not an error")
                .is_none()
        );
    }

    /// GitHub #578: `git checkout` can unlink the old file after an attempt
    /// opened it and before the attempt checks that the path still names it.
    /// The path naming no file then is a change of the source, retried like a
    /// replacement, not a failure to inspect the route.
    #[cfg(unix)]
    #[test]
    fn capture_retries_a_source_unlinked_before_its_identity_check() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        std::fs::write(&path, "{\"generation\":1}\n").expect("write first generation");

        // Unlinked after the read, then created again with the new generation.
        let mut attempts = 0;
        let snapshot = capture_with_retry(&path, None, || {
            attempts += 1;
            if attempts == 1 {
                capture_optional_jsonl_source_attempt(&path, None, &mut || {
                    std::fs::remove_file(&path)
                })
            } else {
                std::fs::write(&path, "{\"generation\":2}\n")?;
                capture_optional_jsonl_source_attempt(&path, None, &mut || Ok(()))
            }
        })
        .expect("an unlinked source is retried")
        .expect("the new generation is captured");
        assert_eq!(attempts, 2);
        assert_eq!(snapshot_text(&snapshot), "{\"generation\":2}\n");

        // Unlinked and never created again: the retryable conflict, not a
        // route error and not an absent source.
        let mut reads = 0_u32;
        let error = capture_optional_jsonl_source_with_retry_impl(&path, None, || {
            reads += 1;
            std::fs::remove_file(&path)
        })
        .expect_err("a source unlinked during capture is not captured");
        assert_eq!(reads, 1, "later attempts find no file to read");
        assert!(
            matches!(error, BeadsError::JsonlSourceUnstable { .. }),
            "unexpected error: {error}"
        );
    }

    /// GitHub #578: reads racing a writer that keeps publishing complete
    /// generations by rename each return one complete generation. Without the
    /// retry, any capture that overlapped a replacement failed.
    #[cfg(unix)]
    #[test]
    fn capture_returns_a_complete_generation_while_a_writer_replaces_the_source() {
        use std::fmt::Write as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (_temp, beads_dir) = setup_test_beads_dir();
        let path = beads_dir.join("issues.jsonl");
        let generations = (0..2)
            .map(|generation| {
                let pad = "x".repeat(200);
                let mut text = String::new();
                for row in 0..200 {
                    writeln!(
                        text,
                        "{{\"id\":\"t-{row}\",\"generation\":{generation},\"pad\":\"{pad}\"}}"
                    )
                    .expect("write to a String");
                }
                text
            })
            .collect::<Vec<_>>();
        let digests = generations
            .iter()
            .map(|text| crate::util::hex_encode(&Sha256::digest(text.as_bytes())))
            .collect::<Vec<_>>();
        std::fs::write(&path, &generations[0]).expect("write first generation");

        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let stop = Arc::clone(&stop);
            let path = path.clone();
            let staged = beads_dir.join("issues.jsonl.tmp");
            std::thread::spawn(move || {
                let mut published = 0_usize;
                while !stop.load(Ordering::Relaxed) {
                    std::fs::write(&staged, &generations[published % 2]).expect("stage");
                    std::fs::rename(&staged, &path).expect("publish");
                    published += 1;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                published
            })
        };

        let captured = (0..200)
            .map(|_| capture_optional_jsonl_source_snapshot(&path))
            .collect::<Vec<_>>();
        stop.store(true, Ordering::Relaxed);
        let published = writer.join().expect("writer thread");

        assert!(published > 1, "the writer must actually race the reads");
        for result in captured {
            let snapshot = result
                .expect("a capture racing atomic replacements succeeds")
                .expect("the source exists");
            assert!(
                digests.iter().any(|digest| digest == snapshot.raw_sha256()),
                "every capture is one complete generation"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn pin_jsonl_target_rejects_symlinked_and_non_directory_parents() {
        use std::os::unix::fs::symlink;

        let temp = canonical_temp_dir();
        let outside = temp.path().join("outside");
        let linked_parent = temp.path().join("linked-parent");
        let non_directory_parent = temp.path().join("not-a-directory");
        std::fs::create_dir(&outside).expect("create outside directory");
        symlink(&outside, &linked_parent).expect("create parent symlink");
        std::fs::write(&non_directory_parent, b"not a directory")
            .expect("write non-directory parent");

        let symlink_error = pin_jsonl_target(&linked_parent.join("issues.jsonl"))
            .expect_err("symlinked parent must be rejected");
        assert!(
            symlink_error.to_string().contains("parent component")
                && symlink_error.to_string().contains("must not be a symlink"),
            "unexpected symlinked-parent error: {symlink_error}"
        );

        let non_directory_error = pin_jsonl_target(&non_directory_parent.join("issues.jsonl"))
            .expect_err("non-directory parent must be rejected");
        assert!(
            non_directory_error
                .to_string()
                .contains("must be a directory"),
            "unexpected non-directory-parent error: {non_directory_error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pin_jsonl_target_rejects_symlinked_and_nonregular_leaves() {
        use std::os::unix::fs::symlink;

        let temp = canonical_temp_dir();
        let parent = temp.path().join("parent");
        let outside = temp.path().join("outside.jsonl");
        let symlink_leaf = parent.join("linked.jsonl");
        let directory_leaf = parent.join("directory.jsonl");
        std::fs::create_dir(&parent).expect("create parent directory");
        std::fs::write(&outside, b"{\"outside\":true}\n").expect("write outside target");
        symlink(&outside, &symlink_leaf).expect("create leaf symlink");
        std::fs::create_dir(&directory_leaf).expect("create directory leaf");

        let symlink_error =
            pin_jsonl_target(&symlink_leaf).expect_err("symlinked leaf must be rejected");
        assert!(
            symlink_error.to_string().contains("leaf")
                && symlink_error.to_string().contains("must not be a symlink"),
            "unexpected symlinked-leaf error: {symlink_error}"
        );
        assert_eq!(
            std::fs::read(&outside).expect("read outside target"),
            b"{\"outside\":true}\n"
        );

        let directory_error =
            pin_jsonl_target(&directory_leaf).expect_err("directory leaf must be rejected");
        assert!(
            directory_error.to_string().contains("not a regular file"),
            "unexpected directory-leaf error: {directory_error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pinned_jsonl_name_rejects_non_leaf_components_and_nul() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let temp = canonical_temp_dir();
        let parent = temp.path().join("parent");
        std::fs::create_dir(&parent).expect("create parent directory");
        let pinned =
            pin_jsonl_target(&parent.join("issues.jsonl")).expect("pin missing JSONL target");

        for invalid in ["", ".", "..", "nested/name", "/absolute"] {
            let error = pinned
                .with_leaf(OsStr::new(invalid))
                .expect_err("non-leaf component must be rejected");
            assert!(
                error
                    .to_string()
                    .contains("one normal filesystem component"),
                "unexpected invalid-leaf error for {invalid:?}: {error}"
            );
        }

        let nul_name = OsString::from_vec(b"nul\0name.jsonl".to_vec());
        let error = pinned
            .with_leaf(&nul_name)
            .expect_err("embedded NUL must be rejected");
        assert!(
            error.to_string().contains("embedded NUL"),
            "unexpected embedded-NUL error: {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pinned_jsonl_parent_detects_route_replacement() {
        let temp = canonical_temp_dir();
        let routed_parent = temp.path().join("live");
        let displaced_parent = temp.path().join("displaced");
        std::fs::create_dir(&routed_parent).expect("create routed parent");
        let pinned = pin_jsonl_target(&routed_parent.join("issues.jsonl"))
            .expect("pin missing JSONL target");

        std::fs::rename(&routed_parent, &displaced_parent).expect("displace pinned parent");
        std::fs::create_dir(&routed_parent).expect("create replacement parent");

        let error = pinned
            .parent()
            .verify_route()
            .expect_err("replacement route must not match pinned parent");
        assert!(
            matches!(error, BeadsError::SyncConflict { .. }),
            "route replacement should be a synchronization conflict: {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pinned_jsonl_parent_reports_disappeared_or_symlinked_route_as_conflict() {
        use std::os::unix::fs::symlink;

        let temp = canonical_temp_dir();
        let routed_parent = temp.path().join("live");
        let displaced_parent = temp.path().join("displaced");
        std::fs::create_dir(&routed_parent).expect("create routed parent");
        let pinned = pin_jsonl_target(&routed_parent.join("issues.jsonl"))
            .expect("pin missing JSONL target");

        std::fs::rename(&routed_parent, &displaced_parent).expect("displace pinned parent");
        let missing_error = pinned
            .parent()
            .verify_route()
            .expect_err("missing route must be a conflict");
        assert!(
            matches!(missing_error, BeadsError::SyncConflict { .. }),
            "missing route should be a synchronization conflict: {missing_error}"
        );

        symlink(&displaced_parent, &routed_parent).expect("replace route with symlink");
        let symlink_error = pinned
            .parent()
            .verify_route()
            .expect_err("symlinked replacement route must be a conflict");
        assert!(
            matches!(symlink_error, BeadsError::SyncConflict { .. }),
            "symlinked route should be a synchronization conflict: {symlink_error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stable_parent_traversal_handles_root_but_root_is_not_a_target_leaf() {
        let root = open_jsonl_directory_via_stable_route(Path::new("/"), Path::new("/"))
            .expect("pin filesystem root");
        assert!(
            root.metadata()
                .expect("inspect pinned filesystem root")
                .is_dir()
        );

        let error =
            pin_jsonl_target(Path::new("/")).expect_err("filesystem root has no target leaf");
        assert!(
            error.to_string().contains("has no leaf name"),
            "unexpected root-target error: {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pinned_jsonl_operations_remain_on_retained_parent_after_route_swap() {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;

        let temp = canonical_temp_dir();
        let routed_parent = temp.path().join("live");
        let displaced_parent = temp.path().join("displaced");
        let target_path = routed_parent.join("issues.jsonl");
        std::fs::create_dir(&routed_parent).expect("create routed parent");
        std::fs::write(&target_path, b"{\"source\":\"pinned\"}\n")
            .expect("write pinned generation");
        let pinned = pin_jsonl_target(&target_path).expect("pin existing JSONL target");
        let sibling = pinned
            .with_leaf(OsStr::new("sibling.jsonl"))
            .expect("derive pinned sibling");

        std::fs::rename(&routed_parent, &displaced_parent).expect("displace pinned parent");
        std::fs::create_dir(&routed_parent).expect("create replacement route");
        std::fs::write(&target_path, b"{\"source\":\"replacement\"}\n")
            .expect("write replacement-route generation");

        let mut opened = pinned
            .open_optional_regular()
            .expect("open through retained parent")
            .expect("pinned target remains present")
            .into_file();
        let mut opened_contents = String::new();
        opened
            .read_to_string(&mut opened_contents)
            .expect("read pinned target");
        assert_eq!(opened_contents, "{\"source\":\"pinned\"}\n");

        let snapshot = pinned.capture().expect("capture through retained parent");
        let mut captured_contents = String::new();
        snapshot
            .reader()
            .read_to_string(&mut captured_contents)
            .expect("read pinned snapshot");
        assert_eq!(captured_contents, "{\"source\":\"pinned\"}\n");

        drop(pinned);
        let mut sibling_file = sibling
            .create_new_regular()
            .expect("derived sibling must retain the pinned parent fd");
        sibling_file
            .write_all(b"{\"sibling\":\"pinned\"}\n")
            .expect("write pinned sibling");
        sibling_file.sync_all().expect("sync pinned sibling");
        assert_eq!(
            sibling_file
                .metadata()
                .expect("inspect pinned sibling")
                .permissions()
                .mode()
                & 0o077,
            0,
            "handle-relative creation must not grant group or other permissions"
        );
        sibling.parent().fsync().expect("sync pinned parent");
        assert_eq!(
            std::fs::read(displaced_parent.join("sibling.jsonl"))
                .expect("read sibling in retained parent"),
            b"{\"sibling\":\"pinned\"}\n"
        );
        assert!(
            !routed_parent.join("sibling.jsonl").exists(),
            "handle-relative creation must not reach the replacement route"
        );
        assert_eq!(
            std::fs::read(&target_path).expect("read replacement-route target"),
            b"{\"source\":\"replacement\"}\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn raw_hashes_distinguish_invalid_utf8_sibling_names() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let temp = canonical_temp_dir();
        let parent = temp.path().join("parent");
        std::fs::create_dir(&parent).expect("create parent directory");
        let pinned =
            pin_jsonl_target(&parent.join("issues.jsonl")).expect("pin missing JSONL target");
        let first_leaf = OsString::from_vec(b"sibling-\x80.jsonl".to_vec());
        let second_leaf = OsString::from_vec(b"sibling-\x81.jsonl".to_vec());
        let first = pinned
            .with_leaf(&first_leaf)
            .expect("derive first invalid-UTF8 sibling");
        let second = pinned
            .with_leaf(&second_leaf)
            .expect("derive second invalid-UTF8 sibling");

        assert_ne!(first.leaf(), second.leaf());
        assert_ne!(first.display_path(), second.display_path());
        assert_ne!(first.leaf_sha256(), second.leaf_sha256());
        assert_ne!(
            external_path_sha256(first.display_path()),
            external_path_sha256(second.display_path())
        );
    }

    #[cfg(not(any(unix, windows)))]
    #[test]
    fn pinned_jsonl_target_fails_closed_without_native_handles() {
        let error = pin_jsonl_target(Path::new("issues.jsonl"))
            .expect_err("unsupported native pinning must fail closed");
        assert!(
            error
                .to_string()
                .contains("Pinned JSONL parent handles are unavailable"),
            "unexpected unsupported-platform pinning error: {error}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_pinned_jsonl_open_capture_and_identity_are_handle_stable() {
        use std::io::Read;

        let temp = TempDir::new().expect("create Windows temp directory");
        let parent = temp.path().join("parent");
        let target = parent.join("issues.jsonl");
        std::fs::create_dir(&parent).expect("create Windows JSONL parent");
        std::fs::write(&target, b"{\"id\":\"br-windows\"}\n").expect("write Windows JSONL source");

        let pinned = pin_jsonl_target(&target).expect("pin Windows JSONL target");
        let opened = pinned
            .open_optional_regular()
            .expect("open Windows JSONL through retained parent")
            .expect("Windows JSONL target should exist");
        assert_eq!(
            opened.identity().volume_serial_number(),
            pinned.parent().identity().volume_serial_number(),
            "file and parent should reside on the same Windows volume"
        );
        assert_eq!(opened.identity().file_index(), opened.identity().inode());

        let snapshot = pinned.capture().expect("capture pinned Windows JSONL");
        assert_eq!(snapshot.identity(), opened.identity());
        let mut contents = String::new();
        snapshot
            .reader()
            .read_to_string(&mut contents)
            .expect("read Windows JSONL snapshot");
        assert_eq!(contents, "{\"id\":\"br-windows\"}\n");
        assert_eq!(
            snapshot.raw_sha256(),
            crate::util::hex_encode(&Sha256::digest(contents.as_bytes()))
        );

        let durability_error = pinned
            .parent()
            .fsync()
            .expect_err("Windows namespace durability must not be falsely certified");
        assert_eq!(durability_error.kind(), std::io::ErrorKind::Unsupported);
        assert!(
            durability_error
                .to_string()
                .contains("cannot certify directory-entry durability")
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_generic_jsonl_pin_rejects_an_existing_writer() {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_DELETE: u32 = 0x0000_0004;

        let temp = TempDir::new().expect("create Windows temp directory");
        let parent = temp.path().join("parent");
        let target = parent.join("issues.jsonl");
        std::fs::create_dir(&parent).expect("create Windows JSONL parent");
        std::fs::write(&target, b"{\"id\":\"br-writer\"}\n").expect("write Windows JSONL source");
        let writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(
                PinnedJsonlName::FILE_SHARE_READ
                    | PinnedJsonlName::FILE_SHARE_WRITE
                    | FILE_SHARE_DELETE,
            )
            .open(&target)
            .expect("open compatible Windows writer");

        let error = pin_jsonl_target(&target)
            .expect_err("generic JSONL pin must not admit an existing writer");
        assert!(
            error
                .to_string()
                .contains("Could not open pinned Windows JSONL leaf"),
            "unexpected writer-exclusion error: {error}"
        );

        drop(writer);
        pin_jsonl_target(&target).expect("JSONL pin should succeed after the writer closes");
    }

    #[cfg(windows)]
    #[test]
    fn windows_authority_identity_guard_denies_replacement_until_comparison_finishes() {
        let temp = TempDir::new().expect("create Windows temp directory");
        let parent = temp.path().join("parent");
        let target = parent.join("database-authority.lock");
        let displaced = parent.join("database-authority.displaced");
        std::fs::create_dir(&parent).expect("create Windows authority parent");
        std::fs::write(&target, b"authority generation").expect("write authority file");

        let guard = open_regular_authority_source(&target)
            .expect("open Windows authority identity guard")
            .expect("authority target exists");
        assert_ne!(guard.identity().file_index(), 0);
        let rename_error = std::fs::rename(&target, &displaced)
            .expect_err("the retained comparison guard must deny path replacement");
        assert!(
            matches!(
                rename_error.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Other
            ),
            "unexpected Windows sharing-violation error: {rename_error}"
        );

        drop(guard);
        std::fs::rename(&target, &displaced)
            .expect("replacement may proceed only after the comparison guard drops");
    }

    #[cfg(windows)]
    #[test]
    fn windows_pinned_jsonl_create_and_link_no_replace_retain_recovery() {
        use std::io::{Read, Write};

        let temp = TempDir::new().expect("create Windows temp directory");
        let parent = temp.path().join("parent");
        std::fs::create_dir(&parent).expect("create Windows JSONL parent");
        let staged_path = parent.join("issues.jsonl.staged.tmp");
        let output_path = parent.join("issues.jsonl");
        let staged = pin_jsonl_target(&staged_path).expect("pin missing Windows staging leaf");
        let output = staged
            .with_sibling_path(&output_path)
            .expect("derive Windows output sibling");

        let mut staged_file = staged
            .create_new_regular()
            .expect("create Windows staging file without clobber");
        staged_file
            .write_all(b"{\"published\":true}\n")
            .expect("write Windows staging file");
        staged_file.sync_all().expect("sync Windows staging file");
        drop(staged_file);

        let staged_identity = staged
            .capture()
            .expect("capture staged Windows generation")
            .identity();
        let linked_identity = staged
            .link_regular_no_replace_to(&output)
            .expect("atomically link staged generation at missing output");
        assert_eq!(linked_identity, staged_identity);
        assert!(
            staged_path.exists(),
            "staged recovery name must remain until exact by-handle cleanup exists"
        );

        let published = output
            .capture()
            .expect("capture published Windows generation");
        assert_eq!(published.identity(), staged_identity);
        let mut contents = String::new();
        published
            .reader()
            .read_to_string(&mut contents)
            .expect("read published Windows generation");
        assert_eq!(contents, "{\"published\":true}\n");

        let error = staged
            .link_regular_no_replace_to(&output)
            .expect_err("no-replace publication must reject an existing output");
        assert!(
            matches!(error, BeadsError::SyncConflict { .. }),
            "existing Windows output should be a synchronization conflict: {error}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_pinned_jsonl_leaf_rejects_alternate_stream_and_hashes_raw_utf16() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        let temp = TempDir::new().expect("create Windows temp directory");
        let parent = temp.path().join("parent");
        std::fs::create_dir(&parent).expect("create Windows JSONL parent");
        let pinned =
            pin_jsonl_target(&parent.join("issues.jsonl")).expect("pin Windows JSONL target");

        let alternate_stream_error = pinned
            .with_leaf(OsStr::new("issues.jsonl:stream"))
            .expect_err("Windows alternate data streams must not be accepted as leaves");
        assert!(
            alternate_stream_error
                .to_string()
                .contains("alternate-data-stream separator")
        );

        let first_leaf = OsString::from_wide(&[
            u16::from(b's'),
            u16::from(b'i'),
            u16::from(b'b'),
            u16::from(b'l'),
            u16::from(b'i'),
            u16::from(b'n'),
            u16::from(b'g'),
            u16::from(b'-'),
            0xd800,
        ]);
        let second_leaf = OsString::from_wide(&[
            u16::from(b's'),
            u16::from(b'i'),
            u16::from(b'b'),
            u16::from(b'l'),
            u16::from(b'i'),
            u16::from(b'n'),
            u16::from(b'g'),
            u16::from(b'-'),
            0xd801,
        ]);
        let first = pinned
            .with_leaf(&first_leaf)
            .expect("derive first raw UTF-16 Windows sibling");
        let second = pinned
            .with_leaf(&second_leaf)
            .expect("derive second raw UTF-16 Windows sibling");
        assert_ne!(first.leaf(), second.leaf());
        assert_ne!(first.leaf_sha256(), second.leaf_sha256());
    }

    #[cfg(windows)]
    #[test]
    fn windows_pinned_jsonl_rejects_reparse_routes_and_pins_open_leaf() {
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let temp = TempDir::new().expect("create Windows temp directory");
        let outside = temp.path().join("outside");
        let parent = temp.path().join("parent");
        std::fs::create_dir(&outside).expect("create outside directory");
        std::fs::create_dir(&parent).expect("create Windows JSONL parent");
        let outside_file = outside.join("outside.jsonl");
        std::fs::write(&outside_file, b"{\"outside\":true}\n")
            .expect("write outside Windows JSONL");

        let linked_parent = temp.path().join("linked-parent");
        match symlink_dir(&outside, &linked_parent) {
            Ok(()) => {
                let error = pin_jsonl_target(&linked_parent.join("issues.jsonl"))
                    .expect_err("Windows parent reparse point must be rejected");
                assert!(
                    error.to_string().contains("non-reparse directory"),
                    "unexpected Windows parent-reparse error: {error}"
                );
            }
            Err(error) if error.raw_os_error() == Some(1314) => {
                eprintln!(
                    "skipping Windows directory-symlink assertion: symbolic-link privilege unavailable"
                );
            }
            Err(error) => assert_eq!(
                error.raw_os_error(),
                Some(1314),
                "create Windows directory symlink: {error}"
            ),
        }

        let linked_leaf = parent.join("linked.jsonl");
        match symlink_file(&outside_file, &linked_leaf) {
            Ok(()) => {
                let error = pin_jsonl_target(&linked_leaf)
                    .expect_err("Windows leaf reparse point must be rejected");
                assert!(
                    error
                        .to_string()
                        .contains("without following reparse points"),
                    "unexpected Windows leaf-reparse error: {error}"
                );
            }
            Err(error) if error.raw_os_error() == Some(1314) => {
                eprintln!(
                    "skipping Windows file-symlink assertion: symbolic-link privilege unavailable"
                );
            }
            Err(error) => assert_eq!(
                error.raw_os_error(),
                Some(1314),
                "create Windows file symlink: {error}"
            ),
        }

        let target = parent.join("issues.jsonl");
        let displaced = parent.join("displaced.jsonl");
        std::fs::write(&target, b"{\"pinned\":true}\n").expect("write pinned Windows JSONL");
        let opened =
            open_jsonl_source_nofollow(&target).expect("open pinned Windows JSONL generation");
        let rename_error = std::fs::rename(&target, &displaced)
            .expect_err("read-only pinned handle must deny Windows rename/delete sharing");
        assert!(
            matches!(
                rename_error.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Other
            ),
            "unexpected Windows sharing-violation error: {rename_error}"
        );
        drop(opened);
        std::fs::rename(&target, &displaced)
            .expect("rename should succeed after pinned Windows handle closes");
    }

    // ========================================================================
    // beads_rust-yyxo: tests for sync-safety invariants under SYNC_SAFETY_INVARIANTS.md
    // PC-1, PC-3, PC-RECOVERY (added 2026-05-09 by audit-2026-05-09)
    // ========================================================================

    /// PC-1 / PC-3: a symlink inside `.beads/` whose canonicalized target
    /// escapes via `..` must be rejected as a SymlinkEscape, not silently
    /// accepted via lexical normalization. Linux-only because Windows
    /// symlink semantics differ.
    #[cfg(unix)]
    #[test]
    fn validate_sync_path_rejects_canonicalized_traversal() {
        use std::os::unix::fs::symlink;

        let (temp, beads_dir) = setup_test_beads_dir();
        // External target outside .beads/
        let external = temp.path().join("external");
        std::fs::create_dir_all(&external).expect("create external");
        let external_target = external.join("escape.jsonl");
        std::fs::write(&external_target, "{}").expect("write external");

        // Create a symlink inside .beads/ that points to the external file
        let symlink_path = beads_dir.join("issues.jsonl");
        symlink(&external_target, &symlink_path).expect("create escape symlink");

        let result = validate_sync_path(&symlink_path, &beads_dir);
        assert!(
            !result.is_allowed(),
            "symlink whose target escapes .beads/ must be rejected; got {result:?}"
        );
        assert!(
            matches!(result, PathValidation::SymlinkEscape { .. }),
            "expected SymlinkEscape, got {result:?}"
        );
    }

    /// PC-RECOVERY: paths under `.beads/.br_recovery/` are NOT directly
    /// validated by `validate_sync_path` (recovery has its own path
    /// validation in `src/config/mod.rs`). This test asserts the contract
    /// boundary: `.bak` extension is NOT in the sync-direct allowlist
    /// (it was never written through sync's path), but the test
    /// allowlist in `tests/e2e_sync_git_safety.rs` recognizes them as
    /// legitimate side-effect writes during sync invocation.
    #[test]
    fn validate_sync_path_does_not_accept_recovery_bak_directly() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let recovery = beads_dir.join(".br_recovery");
        std::fs::create_dir_all(&recovery).expect("create recovery dir");
        let bak = recovery.join("beads.db.20260101_000000_0.bak");
        std::fs::write(&bak, "").expect("write");

        let result = validate_sync_path(&bak, &beads_dir);
        assert!(
            !result.is_allowed(),
            "sync's validate_sync_path must NOT accept .bak (recovery owns its own path validation); got {result:?}"
        );
        assert!(
            matches!(result, PathValidation::DisallowedExtension { .. }),
            "expected DisallowedExtension, got {result:?}"
        );
    }

    /// PC-1 / PC-3: a path constructed to look like `.beads/.git/foo` must
    /// be rejected as `GitPathAttempt` regardless of whether `.beads/.git`
    /// exists or contains the actual repo. Hard invariant NGI-3.
    #[test]
    fn validate_sync_path_rejects_dotgit_under_beads() {
        let (_temp, beads_dir) = setup_test_beads_dir();
        let git_path = beads_dir.join(".git").join("HEAD");

        let result = validate_sync_path(&git_path, &beads_dir);
        assert!(
            !result.is_allowed(),
            ".beads/.git/* must always be rejected; got {result:?}"
        );
        assert!(
            matches!(result, PathValidation::GitPathAttempt { .. }),
            "expected GitPathAttempt, got {result:?}"
        );
    }

    /// PC-1: `validate_sync_path` (the in-tree validator) MUST reject
    /// arbitrary external paths even when `BEADS_JSONL`-style env vars
    /// are NOT in play. Use `validate_sync_path_with_external` when the
    /// caller has explicit external-jsonl authorization.
    #[test]
    fn validate_sync_path_rejects_absolute_external_path() {
        let (temp, beads_dir) = setup_test_beads_dir();
        let external = temp.path().join("outside");
        std::fs::create_dir_all(&external).expect("create external");
        let outside = external.join("issues.jsonl");
        std::fs::write(&outside, "{}").expect("write");

        let result = validate_sync_path(&outside, &beads_dir);
        assert!(
            !result.is_allowed(),
            "external path must be rejected by in-tree validator; got {result:?}"
        );
        assert!(
            matches!(result, PathValidation::OutsideBeadsDir { .. }),
            "expected OutsideBeadsDir, got {result:?}"
        );
    }

    /// PC-1: the explicit-external-jsonl validator
    /// (`validate_sync_path_with_external`) MUST accept a non-`.beads/`
    /// path when `allow_external` is true, but still reject
    /// `.beads/.git/*` and traversal attempts.
    #[test]
    fn validate_sync_path_with_external_accepts_explicit_outside_target() {
        let (temp, beads_dir) = setup_test_beads_dir();
        let external_root = temp.path().join("custom-jsonl-store");
        std::fs::create_dir_all(&external_root).expect("create external root");
        let external_target = external_root.join("my-issues.jsonl");
        std::fs::write(&external_target, "{}").expect("write external");

        let result = validate_sync_path_with_external(&external_target, &beads_dir, true);
        assert!(
            result.is_ok(),
            "explicit external path must be allowed when allow_external=true; got {result:?}"
        );

        // But .git rejection still applies
        let git_under_external = external_root.join(".git").join("HEAD");
        let git_result = validate_sync_path_with_external(&git_under_external, &beads_dir, true);
        assert!(
            git_result.is_err(),
            "explicit external must STILL reject .git/* even with allow_external=true; got {git_result:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_snapshot_backing_lives_beside_the_source_and_is_never_linked() {
        use std::io::{Read, Seek, SeekFrom, Write};
        use std::os::unix::fs::MetadataExt;

        let temp = canonical_temp_dir();
        let beads_dir = temp.path().join(".beads");
        std::fs::create_dir(&beads_dir).expect("create .beads");

        let mut backing =
            open_private_snapshot_backing(Some(&beads_dir), SnapshotBacking::BesideSource)
                .expect("backing beside the source must open");
        assert_eq!(
            backing.metadata().expect("backing metadata").dev(),
            std::fs::metadata(&beads_dir)
                .expect(".beads metadata")
                .dev(),
            "the backing must be allocated on the source's own filesystem"
        );
        assert!(
            std::fs::read_dir(&beads_dir)
                .expect("list .beads")
                .next()
                .is_none(),
            "an anonymous backing must leave no directory entry behind"
        );
        backing
            .write_all(b"{\"id\":\"x\"}\n")
            .expect("write backing");
        backing.seek(SeekFrom::Start(0)).expect("rewind backing");
        let mut contents = String::new();
        backing
            .read_to_string(&mut contents)
            .expect("read backing back");
        assert_eq!(contents, "{\"id\":\"x\"}\n");
    }

    #[test]
    fn private_snapshot_backing_falls_back_to_the_temp_directory() {
        let temp = canonical_temp_dir();
        let missing_parent = temp.path().join("does-not-exist");

        for backing in [
            SnapshotBacking::BesideSource,
            SnapshotBacking::ProcessTempFirst,
        ] {
            open_private_snapshot_backing(Some(&missing_parent), backing)
                .expect("an unusable source directory must fall back to the temp directory");
            open_private_snapshot_backing(Some(Path::new("")), backing)
                .expect("an empty (relative) parent must fall back to the temp directory");
            open_private_snapshot_backing(None, backing)
                .expect("no parent at all must fall back to the temp directory");
        }
    }

    /// GitHub #613: a private read must not create its snapshot backing
    /// under `.beads/`; writes keep the beside-source placement (#436).
    /// `/proc/self/fd` names the directory even of an unlinked `O_TMPFILE`.
    #[cfg(target_os = "linux")]
    #[test]
    fn private_read_snapshot_backing_is_created_outside_the_source_directory() {
        use std::os::fd::AsRawFd;

        let temp = canonical_temp_dir();
        let beads_dir = temp.path().join(".beads");
        std::fs::create_dir(&beads_dir).expect("create .beads");
        let backing_dir = |file: &File| {
            std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).expect("read fd link")
        };

        let read =
            open_private_snapshot_backing(Some(&beads_dir), SnapshotBacking::ProcessTempFirst)
                .expect("read backing");
        let read_path = backing_dir(&read);
        assert!(
            !read_path.starts_with(&beads_dir),
            "a read-only snapshot was backed inside the source directory: {}",
            read_path.display()
        );

        let write = open_private_snapshot_backing(Some(&beads_dir), SnapshotBacking::BesideSource)
            .expect("write backing");
        let write_path = backing_dir(&write);
        assert!(
            write_path.starts_with(&beads_dir),
            "a write snapshot must stay beside its source: {}",
            write_path.display()
        );
    }

    #[cfg(unix)]
    #[test]
    fn canonicalize_internal_jsonl_parent_rewrites_workspace_alias_without_dereferencing_members() {
        use std::os::unix::fs::symlink;

        let temp = canonical_temp_dir();
        let canonical_ws = temp.path().join("canonical");
        let canonical_beads = canonical_ws.join(".beads");
        let alias_ws = temp.path().join("alias");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&canonical_beads).expect("create .beads");
        std::fs::create_dir_all(&outside).expect("create outside");
        symlink(&canonical_ws, &alias_ws).expect("create workspace alias");

        let alias_jsonl = alias_ws.join(".beads").join("issues.jsonl");
        assert_eq!(
            canonicalize_internal_jsonl_parent(&canonical_beads, &alias_jsonl),
            canonical_beads.join("issues.jsonl"),
            "symlinked workspace ancestor must canonicalize to the canonical .beads parent"
        );

        let outside_file = outside.join("evil.jsonl");
        std::fs::write(&outside_file, "{}\n").expect("write outside file");
        let leaf_symlink = canonical_beads.join("linked.jsonl");
        symlink(&outside_file, &leaf_symlink).expect("create leaf symlink");
        let alias_leaf_symlink = alias_ws.join(".beads").join("linked.jsonl");
        assert_eq!(
            canonicalize_internal_jsonl_parent(&canonical_beads, &alias_leaf_symlink),
            canonical_beads.join("linked.jsonl"),
            "symlinked leaf must remain lexical so downstream guards reject it"
        );

        let escape_dir = canonical_beads.join("escape");
        symlink(&outside, &escape_dir).expect("create escape dir symlink");
        let alias_escape = alias_ws.join(".beads").join("escape").join("issues.jsonl");
        assert_eq!(
            canonicalize_internal_jsonl_parent(&canonical_beads, &alias_escape),
            canonical_beads.join("escape").join("issues.jsonl"),
            "symlink below .beads must remain lexical so downstream guards reject it"
        );

        let genuinely_external = outside.join("issues.jsonl");
        assert_eq!(
            canonicalize_internal_jsonl_parent(&canonical_beads, &genuinely_external),
            genuinely_external,
            "external JSONL paths must stay unchanged"
        );
    }
}
