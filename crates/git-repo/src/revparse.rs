//! Naming commits the way git's commands accept them: `HEAD`, `@`, branch, tag and remote names (looked up in git's
//! order), full or abbreviated object names, and the suffixes `~n`, `^`, `^n`, `^{commit}` and `^{tree}`.

use crate::object::Kind;
use crate::oid::{Oid, is_hex_prefix};
use crate::repo::Repository;
use anyhow::{Context, Result, bail, ensure};

/// The reference a short name means, in git's order: as given, `refs/`, tags, branches, remotes, a remote's HEAD.
pub fn dwim_ref(repo: &Repository, name: &str) -> Result<Option<(String, Oid)>> {
    let candidates = [
        name.to_string(),
        format!("refs/{name}"),
        format!("refs/tags/{name}"),
        format!("refs/heads/{name}"),
        format!("refs/remotes/{name}"),
        format!("refs/remotes/{name}/HEAD"),
    ];
    for candidate in candidates {
        if candidate != "HEAD"
            && !candidate.starts_with("refs/")
            && !matches!(candidate.as_str(), "FETCH_HEAD" | "ORIG_HEAD" | "MERGE_HEAD")
        {
            continue;
        }
        if let Some(oid) = read_special(repo, &candidate)?.or(repo.refs.resolve(&candidate)?) {
            return Ok(Some((candidate, oid)));
        }
    }
    Ok(None)
}

fn read_special(repo: &Repository, name: &str) -> Result<Option<Oid>> {
    if matches!(name, "FETCH_HEAD" | "ORIG_HEAD" | "MERGE_HEAD") {
        let text = std::fs::read_to_string(repo.git_dir.join(name)).unwrap_or_default();
        return Ok(text.lines().next().and_then(|l| Oid::from_hex(l.get(..40)?).ok()));
    }
    Ok(None)
}

/// The object a revision names.
pub fn resolve(repo: &Repository, spec: &str) -> Result<Oid> {
    let spec = spec.trim();
    ensure!(!spec.is_empty(), "give a revision");
    // Split off the suffixes, which start at the first `~` or `^`.
    let cut = spec.find(['~', '^']).unwrap_or(spec.len());
    let (name, mut rest) = spec.split_at(cut);
    let name = if name.is_empty() || name == "@" { "HEAD" } else { name };
    let mut oid = match dwim_ref(repo, name)? {
        Some((_, oid)) => oid,
        None if is_hex_prefix(name) => {
            let found = repo.odb.with_prefix(name)?;
            match found.len() {
                0 => bail!("{name} names no object"),
                1 => found[0],
                n => bail!("{name} is ambiguous: {n} objects start with it"),
            }
        }
        None => bail!("{name} is not a branch, tag or commit"),
    };
    while !rest.is_empty() {
        let op = rest.as_bytes()[0];
        rest = &rest[1..];
        if op == b'^' && rest.starts_with('{') {
            let end = rest.find('}').context("a ^{...} suffix is not closed")?;
            let want = &rest[1..end];
            rest = &rest[end + 1..];
            let (kind, peeled) = repo.peel(&oid)?;
            oid = match want {
                "" => peeled,
                "commit" => {
                    ensure!(kind == Kind::Commit, "{spec} is not a commit");
                    peeled
                }
                "tree" => repo.tree_of(&peeled)?,
                other => bail!("^{{{other}}} is not supported"),
            };
            continue;
        }
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        rest = &rest[digits.len()..];
        let n: usize = if digits.is_empty() { 1 } else { digits.parse()? };
        let (_, commit_oid) = repo.peel(&oid)?;
        match op {
            b'~' => {
                oid = commit_oid;
                for _ in 0..n {
                    oid = *repo
                        .commit(&oid)?
                        .parents
                        .first()
                        .with_context(|| format!("{spec} goes past the first commit"))?;
                }
            }
            _ => {
                if n == 0 {
                    oid = commit_oid;
                } else {
                    oid = *repo
                        .commit(&commit_oid)?
                        .parents
                        .get(n - 1)
                        .with_context(|| format!("{spec}: the commit has no parent {n}"))?;
                }
            }
        }
    }
    Ok(oid)
}

/// A revision that must be a commit (tags are followed).
pub fn commit(repo: &Repository, spec: &str) -> Result<Oid> {
    let oid = resolve(repo, spec)?;
    let (kind, peeled) = repo.peel(&oid)?;
    ensure!(kind == Kind::Commit, "{spec} is a {}, not a commit", kind.name());
    Ok(peeled)
}

/// `a..b` (and `a...b`, the commits on either side but not both) split into what to show and what to hide.
pub fn range(repo: &Repository, spec: &str) -> Result<(Vec<Oid>, Vec<Oid>)> {
    if let Some((a, b)) = spec.split_once("...") {
        let a = commit(repo, if a.is_empty() { "HEAD" } else { a })?;
        let b = commit(repo, if b.is_empty() { "HEAD" } else { b })?;
        let bases = crate::revwalk::merge_bases(repo, a, b)?;
        return Ok((vec![a, b], bases));
    }
    if let Some((a, b)) = spec.split_once("..") {
        let a = commit(repo, if a.is_empty() { "HEAD" } else { a })?;
        let b = commit(repo, if b.is_empty() { "HEAD" } else { b })?;
        return Ok((vec![b], vec![a]));
    }
    Ok((vec![commit(repo, spec)?], Vec::new()))
}
