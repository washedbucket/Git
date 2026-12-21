//! Part of `git`, which re-exports it.

pub(crate) use git_object::object;
pub(crate) use git_object::oid;
pub(crate) use git_ops::ops;
pub(crate) use git_pack::pack;
pub(crate) use git_protocol::protocol;
pub(crate) use git_refs::config;
pub(crate) use git_refs::refs;
pub(crate) use git_repo::repo;
pub(crate) use git_repo::revparse;
pub(crate) use git_repo::revwalk;
pub mod credentials;
pub mod remote;
