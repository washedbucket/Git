//! Git in pure Rust, for Cascade and for any program that wants git without the git program.
//!
//! - [`oid`], [`object`]: object names and the four object formats, byte for byte as git writes them.
//! - [`odb`], [`pack`]: loose objects, pack files with delta chains (read, indexed on receipt, written to send) and
//!   alternates.
//! - [`refs`], [`config`]: references with lock files and reflogs, packed refs, and the config files.
//! - [`index`], [`ignore`], [`worktree`]: the staging area (versions 2 to 4), `.gitignore` rules and the work tree.
//! - [`status`], [`diff`]: status in git's letters, Myers diffs as unified patches, rename detection.
//! - [`revwalk`], [`revparse`]: history in date order with path simplification, merge bases, revision names.
//! - [`ops`], [`merge`]: add, rm, commit, branches, switch, reset, tags, three-way merges and stashes.
//! - [`protocol`], [`remote`], [`credentials`]: smart HTTP fetch, clone and push through the Cascade network stack,
//!   with tokens from the environment or git's credential store (`http` feature).
//!
//! Hooks and filter programs are never run: the engine runs no other program at all.

pub use git_diff::diff;
pub use git_index::ignore;
pub use git_index::index;
pub use git_index::worktree;
pub use git_object::object;
pub use git_object::oid;
pub use git_ops::merge;
pub use git_ops::ops;
pub use git_ops::status;
pub use git_pack::odb;
pub use git_pack::pack;
pub use git_protocol::protocol;
#[cfg(feature = "http")]
pub mod cli;

pub use git_refs::config;
pub use git_refs::refs;
#[cfg(feature = "http")]
pub use git_remote::credentials;
#[cfg(feature = "http")]
pub use git_remote::remote;
pub use git_repo::repo;
pub use git_repo::revparse;
pub use git_repo::revwalk;

pub use object::{Commit, Kind, Signature};
pub use oid::Oid;
pub use repo::Repository;
