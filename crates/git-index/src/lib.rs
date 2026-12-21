//! Part of `git`, which re-exports it.

pub(crate) use git_object::object;
pub(crate) use git_object::oid;
pub(crate) use git_refs::refs;
pub mod ignore;
pub mod index;
pub mod worktree;
