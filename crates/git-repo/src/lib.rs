//! Part of `git`, which re-exports it.

pub(crate) use git_index::ignore;
pub(crate) use git_index::index;
pub(crate) use git_index::worktree;
pub(crate) use git_object::object;
pub(crate) use git_object::oid;
pub(crate) use git_pack::odb;
pub(crate) use git_refs::config;
pub(crate) use git_refs::refs;
pub mod repo;
pub mod revparse;
pub mod revwalk;
