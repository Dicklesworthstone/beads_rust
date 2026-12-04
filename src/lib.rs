//! `beads_rust` - Agent-first issue tracker library
//!
//! This crate provides the core functionality for the `br` CLI tool,
//! a Rust port of the classic beads issue tracker.
//!
//! # Architecture
//!
//! The crate is organized into the following modules:
//!
//! - [`cli`] - Command-line interface using clap
//! - [`model`] - Data types (Issue, Dependency, Comment, Event)
//! - [`storage`] - `SQLite` database layer
//! - [`sync`] - JSONL import/export operations
//! - [`config`] - Configuration management
//! - [`cache`] - Pure cache policies for high-RAM acceleration
//! - [`coordination`] - Pure swarm coordination evidence contracts
//! - [`error`] - Error types and handling
//! - [`format`] - Output formatting (text, JSON)
//! - [`util`] - Utility functions (hashing, time, paths)
//! - [`write_combining`] - Compatibility contracts for future write combining

// Deny (not forbid) so the three narrowly scoped exemptions documented in
// Cargo.toml — database-inode authority plus Unix/Windows process shutdown —
// can carry `#[allow(unsafe_code)]`. Everything else must stay free of
// `unsafe`.
#![deny(unsafe_code)]
// Lint configuration is in Cargo.toml [lints.clippy] section
#![allow(clippy::module_name_repetitions)]
// `br serve` (feature `mcp`) instantiates fastmcp's stdio server future, whose
// `Send` proof nests deeper than rustc's default recursion limit of 128. At the
// default the lib build emits the future-incompatible
// `recursion_depth_exceeding_limit` warning (rust-lang/rust#159228), which a
// later compiler turns into a hard error. fastmcp's own stdio server binaries
// raise the limit the same way.
#![cfg_attr(feature = "mcp", recursion_limit = "256")]

pub mod cache;
pub mod cli;
pub mod close_policy;
pub mod config;
pub mod coordination;
pub mod error;
pub mod format;
pub mod franken_sync;
pub mod health;
pub mod inheritance;
pub mod logging;
pub mod model;
pub mod output;
pub mod policy;
pub(crate) mod portable_history;
pub mod shutdown;
pub mod storage;
pub mod sync;
pub mod util;
pub mod validation;
pub mod write_combining;

#[cfg(all(test, unix))]
mod compaction_certificate_tests;

#[cfg(feature = "mcp")]
pub mod mcp;

pub use error::{BeadsError, ErrorCode, Result, StructuredError};

/// Run the CLI application.
///
/// This is the main entry point called from `main()`.
///
/// # Errors
///
/// Returns an error if command execution fails.
#[allow(clippy::missing_const_for_fn)] // Will have side effects once implemented
pub fn run() -> Result<()> {
    // CLI execution is currently handled in main.rs directly.
    // This function can be used for library-level integration tests or embedding.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_returns_ok() {
        assert!(run().is_ok());
    }

    #[test]
    fn structured_error_exit_code_matches_issue_errors() {
        let err = BeadsError::IssueNotFound {
            id: "bd-xyz".to_string(),
        };
        let structured = StructuredError::from_error(&err);
        assert_eq!(structured.code, ErrorCode::IssueNotFound);
        assert_eq!(structured.code.exit_code(), 3);
    }

    #[cfg(feature = "self_update")]
    #[test]
    fn upgrade_module_is_available_when_feature_enabled() {
        let _ = crate::cli::commands::upgrade::execute;
    }
}
