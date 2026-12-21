//! Part of `git`, which re-exports it.
#![allow(clippy::type_complexity)]

pub(crate) use git_diff::diff;
pub(crate) use git_index::index;
pub(crate) use git_index::worktree;
pub(crate) use git_object::object;
pub(crate) use git_object::oid;
pub(crate) use git_refs::config;
pub(crate) use git_refs::refs;
pub(crate) use git_repo::repo;
pub(crate) use git_repo::revwalk;
pub mod merge;
pub mod ops;
pub mod status;
