//! The commands that change a repository: add and remove files, commit, branches, switching (which refuses to lose
//! local changes, as git does), reset, tags, merges and stashes. Each keeps the index, the work tree and the
//! references consistent with what git itself would leave.

use crate::index::{Entry, Index};
use crate::merge::{self, TreeMerge};
use crate::object::{Commit, Kind, Signature, Tag, mode};
use crate::oid::Oid;
use crate::repo::{Flat, Repository};
use crate::revwalk;
use crate::worktree::{self, path_of};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeSet;

/// A path given by a user, made relative to the root with `/` separators.
pub fn clean_path(path: &str) -> Result<Vec<u8>> {
    let text = path.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => bail!("{path} leaves the repository"),
            other => parts.push(other),
        }
    }
    ensure!(!path.starts_with('/') && !path.contains('\0'), "{path} must be relative to the repository");
    ensure!(!parts.iter().any(|p| p.eq_ignore_ascii_case(".git")), "{path} is inside the .git folder");
    Ok(parts.join("/").into_bytes())
}

type Staged = (Entry, Option<(Oid, Vec<u8>)>);

fn entries_for(repo: &Repository, files: &[(&Vec<u8>, Option<u32>)]) -> Result<Vec<Entry>> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()) * 2;
    let read = |part: &[(&Vec<u8>, Option<u32>)]| -> Result<Vec<Staged>> {
        part.iter().map(|&(path, old)| entry_for(repo, path, old)).collect()
    };
    let mut entries = Vec::with_capacity(files.len());
    for batch in files.chunks(4096) {
        let mut fresh = Vec::new();
        std::thread::scope(|scope| {
            let share = batch.len().div_ceil(threads).max(1);
            let running: Vec<_> = batch.chunks(share).map(|part| scope.spawn(move || read(part))).collect();
            for thread in running {
                for (entry, blob) in thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))? {
                    entries.push(entry);
                    fresh.extend(blob);
                }
            }
            Ok::<(), anyhow::Error>(())
        })?;
        repo.odb.write_blobs(fresh)?;
    }
    Ok(entries)
}

fn entry_for(repo: &Repository, path: &[u8], old_mode: Option<u32>) -> Result<Staged> {
    let root = repo.workdir()?;
    let full = path_of(root, path);
    let meta = std::fs::symlink_metadata(&full)
        .with_context(|| format!("{} does not exist", String::from_utf8_lossy(path)))?;
    let options = repo.options();
    let data = worktree::read_blob(&full, &meta, &options)?;
    let oid = Oid::hash(Kind::Blob.name(), &data);
    let blob = (!repo.odb.contains(&oid)).then_some((oid, data));
    let mut entry =
        Entry { mode: worktree::mode_of(&meta, old_mode, &options), oid, path: path.to_vec(), ..Entry::default() };
    entry.set_stat(&meta);
    Ok((entry, blob))
}

/// `git add <paths>`: files are stored and staged, folders add every file in them that is not ignored, and tracked
/// files that are gone from disk are staged as deleted. Naming an ignored file is refused, as git does.
pub fn add(repo: &Repository, paths: &[String]) -> Result<Vec<String>> {
    let root = repo.workdir()?.to_path_buf();
    let mut index = repo.index()?;
    let mut staged = Vec::new();
    for raw in paths {
        let path = clean_path(raw)?;
        let full = if path.is_empty() { root.clone() } else { path_of(&root, &path) };
        let meta = std::fs::symlink_metadata(&full);
        let tracked_under: Vec<Vec<u8>> = index
            .entries
            .iter()
            .filter(|e| {
                path.is_empty()
                    || e.path == path
                    || (e.path.starts_with(&path) && e.path.get(path.len()) == Some(&b'/'))
            })
            .map(|e| e.path.clone())
            .collect();
        match meta {
            Ok(meta) if meta.is_dir() && !index.contains(&path) => {
                let mut ignore = repo.ignore();
                let files = worktree::files_under(&root, &path, &mut ignore)?;
                let present: BTreeSet<&Vec<u8>> = files.iter().collect();
                let mut changed = Vec::new();
                for file in &files {
                    let old = index.get(file).map(|e| e.mode);
                    let unchanged = index
                        .get(file)
                        .and_then(|e| {
                            std::fs::symlink_metadata(path_of(&root, file))
                                .ok()
                                .map(|m| e.stat_matches(&m) && !index.is_racy(e))
                        })
                        .unwrap_or(false);
                    if unchanged {
                        continue;
                    }
                    changed.push((file, old));
                }
                for entry in entries_for(repo, &changed)? {
                    staged.push(String::from_utf8_lossy(&entry.path).into_owned());
                    index.add(entry);
                }
                // Tracked files under the folder that are gone (and not merely ignored) are staged as deleted.
                for gone in tracked_under.iter().filter(|p| !present.contains(p)) {
                    if std::fs::symlink_metadata(path_of(&root, gone)).is_err() {
                        index.remove_path(gone);
                        staged.push(String::from_utf8_lossy(gone).into_owned());
                    }
                }
            }
            Ok(_) => {
                if !index.contains(&path) {
                    let mut ignore = repo.ignore();
                    let parent: Vec<u8> =
                        path.rsplitn(2, |b| *b == b'/').nth(1).map(<[u8]>::to_vec).unwrap_or_default();
                    worktree::files_under(&root, &parent, &mut ignore).ok();
                    ensure!(!ignore.is_ignored(&path, false), "{raw} is ignored by a .gitignore; it was not added");
                }
                let old = index.get(&path).map(|e| e.mode);
                let (entry, blob) = entry_for(repo, &path, old)?;
                repo.odb.write_blobs(blob.into_iter().collect())?;
                index.add(entry);
                staged.push(String::from_utf8_lossy(&path).into_owned());
            }
            Err(_) if !tracked_under.is_empty() => {
                for gone in &tracked_under {
                    index.remove_path(gone);
                    staged.push(String::from_utf8_lossy(gone).into_owned());
                }
            }
            Err(_) => bail!("{raw} did not match any files"),
        }
    }
    index.write(&repo.index_path())?;
    Ok(staged)
}

/// `git add -A`: every change in the work tree, new files included.
pub fn add_all(repo: &Repository) -> Result<Vec<String>> {
    add(repo, &[".".to_string()])
}

/// `git rm`: removes files from the index, and from disk unless `cached`.
pub fn remove(repo: &Repository, paths: &[String], cached: bool) -> Result<Vec<String>> {
    let root = repo.workdir()?.to_path_buf();
    let mut index = repo.index()?;
    let mut removed = Vec::new();
    for raw in paths {
        let path = clean_path(raw)?;
        let targets: Vec<Vec<u8>> = index
            .entries
            .iter()
            .filter(|e| e.path == path || (e.path.starts_with(&path) && e.path.get(path.len()) == Some(&b'/')))
            .map(|e| e.path.clone())
            .collect();
        ensure!(!targets.is_empty(), "{raw} is not tracked");
        for target in targets {
            index.remove_path(&target);
            if !cached {
                worktree::remove_file(&root, &target)?;
            }
            removed.push(String::from_utf8_lossy(&target).into_owned());
        }
    }
    index.write(&repo.index_path())?;
    Ok(removed)
}

/// `git restore --staged <paths>`: the index gets `HEAD`'s version back (or loses the path if `HEAD` lacks it).
pub fn unstage(repo: &Repository, paths: &[String]) -> Result<()> {
    let head = repo.head_flat()?;
    let mut index = repo.index()?;
    for raw in paths {
        let path = clean_path(raw)?;
        let inside = |p: &[u8]| {
            path.is_empty() || p == path.as_slice() || (p.starts_with(&path) && p.get(path.len()) == Some(&b'/'))
        };
        let in_index: Vec<Vec<u8>> = index.entries.iter().filter(|e| inside(&e.path)).map(|e| e.path.clone()).collect();
        let in_head: Vec<(Vec<u8>, (u32, Oid))> =
            head.iter().filter(|(p, _)| inside(p)).map(|(p, v)| (p.clone(), *v)).collect();
        for p in &in_index {
            if !head.contains_key(p) {
                index.remove_path(p);
            }
        }
        for (p, (m, oid)) in in_head {
            let keep_stat = index.get(&p).filter(|e| e.oid == oid && e.mode == m).cloned();
            index.add(keep_stat.unwrap_or(Entry { mode: m, oid, path: p.clone(), ..Entry::default() }));
        }
    }
    index.write(&repo.index_path())?;
    Ok(())
}

/// Removes comment lines and surrounding blank lines and makes sure the message ends in one newline (`--cleanup=strip`).
pub fn clean_message(message: &str) -> String {
    let mut lines: Vec<&str> = message.lines().filter(|l| !l.starts_with('#')).map(str::trim_end).collect();
    while lines.first().is_some_and(|l| l.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    let mut out = String::new();
    let mut blank = false;
    for line in lines {
        if line.is_empty() {
            blank = true;
            continue;
        }
        if blank && !out.is_empty() {
            out.push('\n');
        }
        blank = false;
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// `git commit`: the index becomes a commit on the current branch (or on `HEAD` when detached). A merge in progress
/// becomes a merge commit. With `amend`, the last commit is replaced.
pub fn commit(repo: &Repository, message: &str, amend: bool) -> Result<Oid> {
    let message = clean_message(message);
    ensure!(!message.is_empty(), "the commit message is empty");
    let index = repo.index()?;
    let tree = repo.write_tree(&index)?;
    let head = repo.head()?;
    let mut parents = Vec::new();
    let mut extra = Vec::new();
    let mut author = repo.signature("author")?;
    if amend {
        let old = repo.commit(&head.context("there is no commit to amend")?)?;
        parents = old.parents.clone();
        author = old.author.clone();
        extra = old.extra.iter().filter(|(k, _)| k != "gpgsig" && k != "gpgsig-sha256").cloned().collect();
    } else if let Some(head) = head {
        parents.push(head);
        if let Some(other) = repo.merging() {
            parents.push(other);
        }
    }
    let committer = repo.signature("committer")?;
    let subject = message.lines().next().unwrap_or("").to_string();
    let commit = Commit { tree, parents: parents.clone(), author, committer: committer.clone(), extra, message };
    let oid = repo.odb.write(Kind::Commit, &commit.write())?;
    let reflog = if amend {
        format!("commit (amend): {subject}")
    } else if parents.is_empty() {
        format!("commit (initial): {subject}")
    } else if parents.len() > 1 {
        format!("commit (merge): {subject}")
    } else {
        format!("commit: {subject}")
    };
    repo.refs.update("HEAD", oid, Some(head), &committer, &reflog)?;
    for file in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE"] {
        let _ = std::fs::remove_file(repo.git_dir.join(file));
    }
    Ok(oid)
}

/// The local branches with a mark on the current one.
pub fn branches(repo: &Repository) -> Result<Vec<(String, bool)>> {
    let current = repo.refs.head_branch()?;
    Ok(repo
        .refs
        .list("refs/heads/")?
        .into_iter()
        .map(|(name, _)| {
            let is_current = current.as_deref() == Some(name.as_str());
            (name.trim_start_matches("refs/heads/").to_string(), is_current)
        })
        .collect())
}

pub fn create_branch(repo: &Repository, name: &str, start: Option<Oid>, force: bool) -> Result<Oid> {
    let full = format!("refs/heads/{name}");
    crate::refs::check_name(&full)?;
    let at = match start {
        Some(oid) => oid,
        None => repo.head()?.context("there is no commit yet to start a branch from")?,
    };
    let expected = if force { None } else { Some(None) };
    if !force && repo.refs.resolve(&full)?.is_some() {
        bail!("a branch named {name} already exists");
    }
    repo.refs.update(
        &full,
        at,
        expected,
        &repo.signature("committer").unwrap_or_else(|_| Signature::now("cascade", "cascade@localhost")),
        &format!("branch: Created from {}", at.short(7)),
    )?;
    Ok(at)
}

pub fn delete_branch(repo: &Repository, name: &str, force: bool) -> Result<()> {
    let full = format!("refs/heads/{name}");
    ensure!(
        repo.refs.head_branch()?.as_deref() != Some(full.as_str()),
        "{name} is the current branch; switch to another first"
    );
    let tip = repo.refs.resolve(&full)?.with_context(|| format!("there is no branch {name}"))?;
    if !force {
        let target = repo.upstream(name).and_then(|u| repo.refs.resolve(&u).ok().flatten()).or(repo.head()?);
        if let Some(target) = target {
            ensure!(
                revwalk::is_ancestor(repo, tip, target)?,
                "{name} has commits that are not merged; delete it with force if you are sure"
            );
        }
    }
    repo.refs.delete(&full)
}

/// True when the work tree file differs from the index entry.
fn worktree_differs(repo: &Repository, index: &Index, entry: &Entry) -> Result<bool> {
    let root = repo.workdir()?;
    let full = path_of(root, &entry.path);
    let Ok(meta) = std::fs::symlink_metadata(&full) else { return Ok(true) };
    if entry.stat_matches(&meta) && !index.is_racy(entry) {
        return Ok(false);
    }
    let options = repo.options();
    if meta.is_dir() {
        return Ok(entry.mode != mode::GITLINK);
    }
    let data = worktree::read_blob(&full, &meta, &options)?;
    Ok(Oid::hash("blob", &data) != entry.oid || worktree::mode_of(&meta, Some(entry.mode), &options) != entry.mode)
}

/// Moves the index and the work tree from `from` to `to`. Paths the switch does not touch keep their local changes;
/// paths it touches must have none (unless `force`), and an untracked file is never overwritten.
pub fn switch_trees(repo: &Repository, from: &Flat, to: &Flat, force: bool) -> Result<()> {
    let root = repo.workdir()?.to_path_buf();
    let options = repo.options();
    let mut index = repo.index()?;
    ensure!(force || !index.has_conflicts(), "resolve the conflicts first (or reset)");
    let mut touched: Vec<&Vec<u8>> = from.keys().chain(to.keys()).filter(|p| from.get(*p) != to.get(*p)).collect();
    touched.sort();
    touched.dedup();
    if !force {
        let mut blocked = Vec::new();
        for path in &touched {
            let want = to.get(*path);
            let entry = index.get(path).cloned();
            match entry {
                Some(entry) => {
                    let staged = from.get(*path).map(|(m, o)| (*m, *o)) != Some((entry.mode, entry.oid));
                    let already = want.map(|(m, o)| (*m, *o)) == Some((entry.mode, entry.oid));
                    if (staged && !already) || worktree_differs(repo, &index, &entry)? {
                        blocked.push(String::from_utf8_lossy(path).into_owned());
                    }
                }
                None => {
                    if from.contains_key(*path) {
                        // deleted and staged as deleted: fine unless the target brings it back changed
                        continue;
                    }
                    let full = path_of(&root, path);
                    if let Ok(meta) = std::fs::symlink_metadata(&full)
                        && !meta.is_dir()
                    {
                        let same = want.is_some_and(|(_, oid)| {
                            worktree::read_blob(&full, &meta, &options)
                                .map(|d| Oid::hash("blob", &d) == *oid)
                                .unwrap_or(false)
                        });
                        if !same {
                            blocked.push(format!("{} (untracked)", String::from_utf8_lossy(path)));
                        }
                    }
                }
            }
        }
        if !blocked.is_empty() {
            bail!(
                "your local changes to these files would be overwritten; commit or stash them first: {}",
                blocked.into_iter().take(20).collect::<Vec<_>>().join(", ")
            );
        }
    }
    for path in touched {
        match to.get(path) {
            Some((m, oid)) => {
                let data = if *m == mode::GITLINK {
                    std::fs::create_dir_all(path_of(&root, path))?;
                    Vec::new()
                } else {
                    repo.odb.read_kind(oid, Kind::Blob)?
                };
                let mut entry = Entry { mode: *m, oid: *oid, path: path.clone(), ..Entry::default() };
                if *m != mode::GITLINK {
                    let meta = worktree::write_file(&root, path, *m, &data, &options)?;
                    entry.set_stat(&meta);
                }
                index.add(entry);
            }
            None => {
                index.remove_path(path);
                worktree::remove_file(&root, path)?;
            }
        }
    }
    index.write(&repo.index_path())?;
    Ok(())
}

/// `git switch <branch>` (or `-c` to create it at `HEAD`). A branch that only exists on a remote is created to track
/// it, as git does.
pub fn switch(repo: &Repository, name: &str, create: bool) -> Result<()> {
    let full = format!("refs/heads/{name}");
    crate::refs::check_name(&full)?;
    if create {
        if let Some(head) = repo.head()? {
            create_branch(repo, name, Some(head), false)?;
        } else {
            ensure!(repo.refs.resolve(&full)?.is_none(), "a branch named {name} already exists");
        }
        return repo.refs.set_symbolic("HEAD", &full);
    }
    let target = match repo.refs.resolve(&full)? {
        Some(oid) => oid,
        None => {
            // `origin/<name>` and the like: make a local branch that tracks it.
            let remotes = repo.refs.list("refs/remotes/")?;
            let found: Vec<&(String, Oid)> =
                remotes.iter().filter(|(r, _)| r.split('/').skip(3).collect::<Vec<_>>().join("/") == name).collect();
            ensure!(found.len() == 1, "there is no branch named {name}");
            let (remote_ref, oid) = found[0];
            let remote = remote_ref.split('/').nth(2).unwrap_or("origin").to_string();
            create_branch(repo, name, Some(*oid), false)?;
            let config = repo.common_dir.join("config");
            crate::config::set(&config, &format!("branch.{name}.remote"), Some(&remote))?;
            crate::config::set(&config, &format!("branch.{name}.merge"), Some(&full))?;
            *oid
        }
    };
    let from = repo.head_flat()?;
    let to = repo.flatten(&repo.commit(&target)?.tree)?;
    switch_trees(repo, &from, &to, false)?;
    let who = repo.signature("committer").unwrap_or_else(|_| Signature::now("cascade", "cascade@localhost"));
    let old_name = repo.branch()?.unwrap_or_else(|| repo.head().ok().flatten().map(|h| h.short(7)).unwrap_or_default());
    let old = repo.head()?.unwrap_or(Oid::ZERO);
    repo.refs.set_symbolic("HEAD", &full)?;
    repo.refs.log("HEAD", old, target, &who, &format!("checkout: moving from {old_name} to {name}"));
    Ok(())
}

/// `git switch --detach <commit>`.
pub fn detach(repo: &Repository, target: Oid) -> Result<()> {
    let from = repo.head_flat()?;
    let to = repo.flatten(&repo.commit(&target)?.tree)?;
    switch_trees(repo, &from, &to, false)?;
    let who = repo.signature("committer").unwrap_or_else(|_| Signature::now("cascade", "cascade@localhost"));
    repo.refs.detach(target, &who, &format!("checkout: moving to {}", target.short(7)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reset {
    /// Move the branch only.
    Soft,
    /// Move the branch and set the index to the commit; the work tree keeps its changes.
    Mixed,
    /// Move the branch and set the index and the work tree to the commit; local changes to tracked files are lost.
    Hard,
    /// Like `Hard`, but refuses when a file that has to change also has local changes, and keeps the other changes.
    Keep,
}

pub fn reset(repo: &Repository, target: Oid, how: Reset) -> Result<()> {
    let to = repo.flatten(&repo.commit(&target)?.tree)?;
    match how {
        Reset::Soft => {}
        Reset::Mixed => {
            let old = repo.index()?;
            let mut index = Index::default();
            for (path, (m, oid)) in &to {
                let kept = old.get(path).filter(|e| e.oid == *oid && e.mode == *m).cloned();
                index.entries.push(kept.unwrap_or(Entry {
                    mode: *m,
                    oid: *oid,
                    path: path.clone(),
                    ..Entry::default()
                }));
            }
            index.write(&repo.index_path())?;
        }
        Reset::Keep => {
            let from = repo.head_flat()?;
            switch_trees(repo, &from, &to, false)?;
        }
        Reset::Hard => {
            // Everything the index tracks is "from", so files staged but not committed are removed too.
            let index = repo.index()?;
            let from: Flat =
                index.entries.iter().filter(|e| e.stage() == 0).map(|e| (e.path.clone(), (e.mode, e.oid))).collect();
            let mut clean = Index::default();
            for entry in index.entries.iter().filter(|e| e.stage() == 0) {
                clean.entries.push(entry.clone());
            }
            clean.write(&repo.index_path())?;
            switch_trees(repo, &from, &to, true)?;
            // Files that matched in both but were changed on disk are written back too.
            let root = repo.workdir()?.to_path_buf();
            let options = repo.options();
            let mut index = repo.index()?;
            let paths: Vec<Vec<u8>> = to.keys().cloned().collect();
            for path in paths {
                let entry = index.get(&path).cloned();
                if let Some(entry) = entry
                    && worktree_differs(repo, &index, &entry)?
                {
                    let data = repo.odb.read_kind(&entry.oid, Kind::Blob)?;
                    let meta = worktree::write_file(&root, &path, entry.mode, &data, &options)?;
                    let mut fresh = entry.clone();
                    fresh.set_stat(&meta);
                    index.add(fresh);
                }
            }
            index.write(&repo.index_path())?;
            for file in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE"] {
                let _ = std::fs::remove_file(repo.git_dir.join(file));
            }
        }
    }
    let who = repo.signature("committer").unwrap_or_else(|_| Signature::now("cascade", "cascade@localhost"));
    repo.refs.update("HEAD", target, None, &who, &format!("reset: moving to {}", target.short(7)))
}

/// `git tag <name> [<target>]`, annotated when a message is given.
pub fn tag(repo: &Repository, name: &str, target: Oid, message: Option<&str>, force: bool) -> Result<Oid> {
    let full = format!("refs/tags/{name}");
    crate::refs::check_name(&full)?;
    ensure!(force || repo.refs.resolve(&full)?.is_none(), "a tag named {name} already exists");
    let who = repo.signature("committer")?;
    let value = match message {
        Some(message) => {
            let (kind, _) = repo.peel(&target)?;
            let tag = Tag {
                object: target,
                kind,
                name: name.to_string(),
                tagger: Some(who.clone()),
                message: clean_message(message),
            };
            repo.odb.write(Kind::Tag, &tag.write())?
        }
        None => target,
    };
    repo.refs.update(&full, value, None, &who, "tag")?;
    Ok(value)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    UpToDate,
    FastForward(Oid),
    Merged(Oid),
    /// The paths left in conflict; the merge waits for them to be resolved and committed.
    Conflicts(Vec<String>),
    /// Merged cleanly and staged, waiting for the commit (`--no-commit`).
    Pending,
}

/// How a merge treats history.
#[derive(Debug, Clone, Default)]
pub struct MergeOptions {
    pub ff_only: bool,
    /// Make a merge commit even when a fast-forward is possible.
    pub no_ff: bool,
    /// Stop before the commit.
    pub no_commit: bool,
    /// The merge commit's message, instead of `Merge <label>`.
    pub message: Option<String>,
}

/// `git merge <other>`: fast-forwards when it can, otherwise merges the trees against the merge base and commits,
/// or leaves conflicts marked in the files and the index (stages 1, 2 and 3) with `MERGE_HEAD` set.
pub fn merge(repo: &Repository, other: Oid, label: &str, ff_only: bool) -> Result<MergeOutcome> {
    merge_with(repo, other, label, MergeOptions { ff_only, ..Default::default() })
}

pub fn merge_with(repo: &Repository, other: Oid, label: &str, options: MergeOptions) -> Result<MergeOutcome> {
    let ff_only = options.ff_only;
    ensure!(repo.merging().is_none(), "a merge is already in progress; commit it or reset");
    let Some(head) = repo.head()? else {
        // Nothing here yet: the other side is simply taken.
        let to = repo.flatten(&repo.commit(&other)?.tree)?;
        switch_trees(repo, &Flat::new(), &to, false)?;
        let who = repo.signature("committer").unwrap_or_else(|_| Signature::now("cascade", "cascade@localhost"));
        repo.refs.update("HEAD", other, Some(None), &who, &format!("merge {label}: Fast-forward"))?;
        return Ok(MergeOutcome::FastForward(other));
    };
    if revwalk::is_ancestor(repo, other, head)? {
        return Ok(MergeOutcome::UpToDate);
    }
    let who = repo.signature("committer").unwrap_or_else(|_| Signature::now("cascade", "cascade@localhost"));
    if revwalk::is_ancestor(repo, head, other)? && !options.no_ff {
        let from = repo.head_flat()?;
        let to = repo.flatten(&repo.commit(&other)?.tree)?;
        switch_trees(repo, &from, &to, false)?;
        repo.refs.update("HEAD", other, Some(Some(head)), &who, &format!("merge {label}: Fast-forward"))?;
        return Ok(MergeOutcome::FastForward(other));
    }
    ensure!(!ff_only, "the branches have both changed, so a fast-forward is not possible; merge or rebase instead");
    // A merge needs a clean index: staged work would be mixed into the merge commit.
    let index = repo.index()?;
    let ours_flat = repo.head_flat()?;
    let staged: Vec<&Entry> =
        index.entries.iter().filter(|e| ours_flat.get(&e.path) != Some(&(e.mode, e.oid))).collect();
    ensure!(
        staged.is_empty() && index.entries.iter().filter(|e| e.stage() == 0).count() == ours_flat.len(),
        "commit or stash your staged changes before merging"
    );
    let base = revwalk::merge_base(repo, head, other)?;
    let base_flat = match base {
        Some(b) => repo.flatten(&repo.commit(&b)?.tree)?,
        None => Flat::new(),
    };
    let theirs_flat = repo.flatten(&repo.commit(&other)?.tree)?;
    let TreeMerge { clean, conflicts } = merge::merge_trees(repo, &base_flat, &ours_flat, &theirs_flat, "HEAD", label)?;
    // Move the work tree to the settled result first (refusing if local changes are in the way).
    switch_trees(repo, &ours_flat, &clean, false)?;
    let message = match &options.message {
        Some(m) => format!("{}\n", m.trim_end()),
        None => format!("Merge {label}\n"),
    };
    if conflicts.is_empty() && options.no_commit {
        std::fs::write(repo.git_dir.join("MERGE_HEAD"), format!("{other}\n"))?;
        std::fs::write(repo.git_dir.join("MERGE_MSG"), &message)?;
        std::fs::write(repo.git_dir.join("MERGE_MODE"), "no-ff")?;
        return Ok(MergeOutcome::Pending);
    }
    if conflicts.is_empty() {
        let entries: Vec<(&[u8], u32, Oid)> = clean.iter().map(|(p, (m, o))| (p.as_slice(), *m, *o)).collect();
        let tree = repo.write_tree_from(&entries)?;
        let commit = Commit {
            tree,
            parents: vec![head, other],
            author: repo.signature("author")?,
            committer: who.clone(),
            extra: Vec::new(),
            message,
        };
        let oid = repo.odb.write(Kind::Commit, &commit.write())?;
        repo.refs.update(
            "HEAD",
            oid,
            Some(Some(head)),
            &who,
            &format!("merge {label}: Merge made by the 'ort' strategy."),
        )?;
        return Ok(MergeOutcome::Merged(oid));
    }
    let paths = record_conflicts(repo, &conflicts)?;
    std::fs::write(repo.git_dir.join("MERGE_HEAD"), format!("{other}\n"))?;
    std::fs::write(
        repo.git_dir.join("MERGE_MSG"),
        format!("{message}\n# Conflicts:\n{}", paths.iter().map(|p| format!("#\t{p}\n")).collect::<String>()),
    )?;
    std::fs::write(repo.git_dir.join("MERGE_MODE"), "")?;
    Ok(MergeOutcome::Conflicts(paths))
}

/// Leaves each conflict as git does: stages 1, 2 and 3 in the index and the marked text in the work tree. Returns the
/// paths.
pub fn record_conflicts(repo: &Repository, conflicts: &[merge::Conflict]) -> Result<Vec<String>> {
    let root = repo.workdir()?.to_path_buf();
    let options = repo.options();
    let mut index = repo.index()?;
    let mut paths = Vec::new();
    for conflict in conflicts {
        index.remove_path(&conflict.path);
        for (stage, side) in [(1u8, conflict.base), (2, conflict.ours), (3, conflict.theirs)] {
            if let Some((m, oid)) = side {
                let mut entry = Entry { mode: m, oid, path: conflict.path.clone(), ..Entry::default() };
                entry.set_stage(stage);
                index.put(entry);
            }
        }
        if let Some((m, data)) = &conflict.worktree {
            worktree::write_file(&root, &conflict.path, *m, data, &options)?;
        }
        paths.push(String::from_utf8_lossy(&conflict.path).into_owned());
    }
    index.write(&repo.index_path())?;
    Ok(paths)
}

/// `git branch -m <old> <new>`: the branch, `HEAD` if it was on it, and the branch's settings move to the new name.
pub fn rename_branch(repo: &Repository, old: &str, new: &str) -> Result<()> {
    let (from, to) = (format!("refs/heads/{old}"), format!("refs/heads/{new}"));
    crate::refs::check_name(&to)?;
    let oid = repo.refs.resolve(&from)?.with_context(|| format!("there is no branch named {old}"))?;
    ensure!(repo.refs.resolve(&to)?.is_none(), "a branch named {new} already exists");
    let who = repo.signature("committer").unwrap_or_else(|_| Signature::now("cascade", "cascade@localhost"));
    let current = repo.branch()?.as_deref() == Some(old);
    repo.refs.update(&to, oid, None, &who, &format!("branch: renamed {from} to {to}"))?;
    if current {
        repo.refs.set_symbolic("HEAD", &to)?;
    }
    repo.refs.delete(&from)?;
    let config = repo.common_dir.join("config");
    for key in ["remote", "merge"] {
        if let Some(value) = repo.config.get(&format!("branch.{old}.{key}")).map(str::to_string) {
            crate::config::set(&config, &format!("branch.{new}.{key}"), Some(&value))?;
        }
    }
    crate::config::remove_section(&config, "branch", Some(old))?;
    Ok(())
}

fn ensure_clean_index(repo: &Repository, what: &str) -> Result<()> {
    let index = repo.index()?;
    let ours = repo.head_flat()?;
    let staged = index.entries.iter().any(|e| ours.get(&e.path) != Some(&(e.mode, e.oid)));
    ensure!(
        !staged && index.entries.iter().filter(|e| e.stage() == 0).count() == ours.len(),
        "commit or stash your staged changes before {what}"
    );
    Ok(())
}

/// Which of the two replays a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// `git cherry-pick`: the commit's change is applied again on top of `HEAD`.
    Cherry,
    /// `git revert`: the commit's change is undone on top of `HEAD`.
    Revert,
}

/// The cherry-pick or revert that stopped on conflicts.
pub fn pick_state(repo: &Repository) -> Option<(Pick, Oid)> {
    [("CHERRY_PICK_HEAD", Pick::Cherry), ("REVERT_HEAD", Pick::Revert)].into_iter().find_map(|(file, kind)| {
        let text = std::fs::read_to_string(repo.git_dir.join(file)).ok()?;
        Some((kind, Oid::from_hex(text.lines().next()?.trim()).ok()?))
    })
}

fn clear_pick_state(repo: &Repository) {
    for file in ["CHERRY_PICK_HEAD", "REVERT_HEAD", "MERGE_MSG", "MERGE_MODE", "MERGE_HEAD"] {
        let _ = std::fs::remove_file(repo.git_dir.join(file));
    }
}

fn commit_pick(repo: &Repository, head: Oid, message: &str, author: Signature, reflog: &str) -> Result<Oid> {
    let tree = repo.write_tree(&repo.index()?)?;
    let committer = repo.signature("committer")?;
    let commit = Commit {
        tree,
        parents: vec![head],
        author,
        committer: committer.clone(),
        extra: Vec::new(),
        message: message.into(),
    };
    let oid = repo.odb.write(Kind::Commit, &commit.write())?;
    repo.refs.update("HEAD", oid, Some(Some(head)), &committer, reflog)?;
    Ok(oid)
}

fn apply_pick(
    repo: &Repository,
    head: Oid,
    oid: Oid,
    kind: Pick,
    no_commit: bool,
    record_origin: bool,
) -> Result<MergeOutcome> {
    let picked = repo.commit(&oid)?;
    ensure!(picked.parents.len() <= 1, "{} is a merge, which cannot be replayed here", oid.short(7));
    let parent = match picked.parents.first() {
        Some(p) => repo.flatten(&repo.commit(p)?.tree)?,
        None => Flat::new(),
    };
    let this = repo.flatten(&picked.tree)?;
    let ours = repo.head_flat()?;
    let (base, theirs) = match kind {
        Pick::Cherry => (&parent, &this),
        Pick::Revert => (&this, &parent),
    };
    let label = match kind {
        Pick::Cherry => format!("{} ({})", oid.short(7), picked.subject()),
        Pick::Revert => format!("parent of {} ({})", oid.short(7), picked.subject()),
    };
    let TreeMerge { clean, conflicts } = merge::merge_trees(repo, base, &ours, theirs, "HEAD", &label)?;
    switch_trees(repo, &ours, &clean, false)?;
    let message = match kind {
        Pick::Cherry if record_origin => {
            format!("{}\n\n(cherry picked from commit {oid})\n", picked.message.trim_end())
        }
        Pick::Cherry => picked.message.clone(),
        Pick::Revert => format!("Revert \"{}\"\n\nThis reverts commit {oid}.\n", picked.subject()),
    };
    if !conflicts.is_empty() {
        let paths = record_conflicts(repo, &conflicts)?;
        let file = if kind == Pick::Cherry { "CHERRY_PICK_HEAD" } else { "REVERT_HEAD" };
        std::fs::write(repo.git_dir.join(file), format!("{oid}\n"))?;
        std::fs::write(
            repo.git_dir.join("MERGE_MSG"),
            format!("{message}\n# Conflicts:\n{}", paths.iter().map(|p| format!("#\t{p}\n")).collect::<String>()),
        )?;
        return Ok(MergeOutcome::Conflicts(paths));
    }
    if clean == ours {
        return Ok(MergeOutcome::UpToDate);
    }
    if no_commit {
        return Ok(MergeOutcome::Pending);
    }
    let (author, reflog) = match kind {
        Pick::Cherry => (picked.author.clone(), format!("cherry-pick: {}", picked.subject())),
        Pick::Revert => (repo.signature("author")?, format!("revert: {}", picked.subject())),
    };
    Ok(MergeOutcome::Merged(commit_pick(repo, head, &message, author, &reflog)?))
}

/// `git cherry-pick [--no-commit] <commit>` and `git revert <commit>`.
pub fn pick(repo: &Repository, oid: Oid, kind: Pick, no_commit: bool, record_origin: bool) -> Result<MergeOutcome> {
    ensure!(
        repo.merging().is_none() && pick_state(repo).is_none() && !rebasing(repo),
        "another merge, cherry-pick, revert or rebase is in progress; finish or abort it first"
    );
    let head = repo.head()?.context("there is no commit yet to apply onto")?;
    ensure_clean_index(repo, "replaying a commit")?;
    apply_pick(repo, head, oid, kind, no_commit, record_origin)
}

/// `git cherry-pick --continue` and `git revert --continue`: commits what was resolved. `None` when nothing is left
/// to commit.
pub fn continue_pick(repo: &Repository) -> Result<Option<Oid>> {
    let (kind, oid) = pick_state(repo).context("there is no cherry-pick or revert in progress")?;
    let index = repo.index()?;
    ensure!(!index.has_conflicts(), "there are unresolved conflicts; resolve them and stage the files first");
    let head = repo.head()?.context("there is no commit")?;
    let message = clean_message(&std::fs::read_to_string(repo.git_dir.join("MERGE_MSG")).unwrap_or_default());
    let tree = repo.write_tree(&index)?;
    let result = if tree == repo.commit(&head)?.tree {
        None
    } else {
        let picked = repo.commit(&oid)?;
        let (author, reflog) = match kind {
            Pick::Cherry => (picked.author.clone(), format!("cherry-pick: {}", picked.subject())),
            Pick::Revert => (repo.signature("author")?, format!("revert: {}", picked.subject())),
        };
        Some(commit_pick(repo, head, &message, author, &reflog)?)
    };
    clear_pick_state(repo);
    Ok(result)
}

/// Puts everything back to `HEAD`, including the files a conflict created, and forgets the operation in progress.
fn abort_to_head(repo: &Repository) -> Result<()> {
    let head = repo.head()?.context("there is no commit to return to")?;
    let tracked = repo.head_flat()?;
    let root = repo.workdir()?.to_path_buf();
    let index = repo.index()?;
    for entry in index.entries.iter().filter(|e| e.stage() != 0 && !tracked.contains_key(&e.path)) {
        let _ = worktree::remove_file(&root, &entry.path);
    }
    reset(repo, head, Reset::Hard)?;
    clear_pick_state(repo);
    Ok(())
}

/// `git merge --abort`, `git cherry-pick --abort`, `git revert --abort`.
pub fn abort_operation(repo: &Repository) -> Result<()> {
    ensure!(
        repo.merging().is_some() || pick_state(repo).is_some(),
        "there is no merge, cherry-pick or revert in progress"
    );
    abort_to_head(repo)
}

/// `git cherry-pick --quit`: forgets the operation and leaves the files as they are.
pub fn quit_operation(repo: &Repository) {
    clear_pick_state(repo);
}

/// `git merge --continue`: commits the resolved merge.
pub fn continue_merge(repo: &Repository) -> Result<Oid> {
    ensure!(repo.merging().is_some(), "there is no merge in progress");
    ensure!(!repo.index()?.has_conflicts(), "there are unresolved conflicts; resolve them and stage the files first");
    let message = std::fs::read_to_string(repo.git_dir.join("MERGE_MSG")).unwrap_or_default();
    commit(repo, &message, false)
}

fn rebase_dir(repo: &Repository) -> std::path::PathBuf {
    repo.git_dir.join("rebase-merge")
}

pub fn rebasing(repo: &Repository) -> bool {
    rebase_dir(repo).is_dir()
}

fn rebase_read(repo: &Repository, name: &str) -> String {
    std::fs::read_to_string(rebase_dir(repo).join(name)).unwrap_or_default().trim().to_string()
}

fn rebase_finish(repo: &Repository) -> Result<MergeOutcome> {
    let head = repo.head()?.context("there is no commit")?;
    let name = rebase_read(repo, "head-name");
    let onto = rebase_read(repo, "onto");
    if name.starts_with("refs/heads/") {
        let who = repo.signature("committer").unwrap_or_else(|_| Signature::now("cascade", "cascade@localhost"));
        repo.refs.update(&name, head, None, &who, &format!("rebase (finish): {name} onto {onto}"))?;
        repo.refs.set_symbolic("HEAD", &name)?;
    }
    let _ = std::fs::remove_dir_all(rebase_dir(repo));
    Ok(MergeOutcome::Merged(head))
}

fn rebase_run(repo: &Repository) -> Result<MergeOutcome> {
    loop {
        let todo = rebase_read(repo, "todo");
        let mut lines = todo.lines();
        let Some(first) = lines.next() else { return rebase_finish(repo) };
        let oid = Oid::from_hex(first.trim())?;
        let rest: String = lines.map(|l| format!("{l}\n")).collect();
        std::fs::write(rebase_dir(repo).join("todo"), rest)?;
        std::fs::write(rebase_dir(repo).join("stopped-sha"), format!("{oid}\n"))?;
        let head = repo.head()?.context("there is no commit")?;
        if let MergeOutcome::Conflicts(paths) = apply_pick(repo, head, oid, Pick::Cherry, false, false)? {
            // git keeps no CHERRY_PICK_HEAD during a rebase; the commit that stopped it is noted in the rebase folder.
            let _ = std::fs::remove_file(repo.git_dir.join("CHERRY_PICK_HEAD"));
            std::fs::write(rebase_dir(repo).join("pending"), format!("{oid}\n"))?;
            return Ok(MergeOutcome::Conflicts(paths));
        }
    }
}

/// `git rebase <upstream>`: the commits of the current branch that `onto` does not have are replayed on top of it
/// one by one (merges are dropped, commits that become empty too). A conflict stops it, with the rest kept in
/// `.git/rebase-merge` for `--continue`, `--skip` and `--abort`.
pub fn rebase_start(repo: &Repository, onto: Oid) -> Result<MergeOutcome> {
    rebase_onto(repo, onto, onto)
}

/// `git rebase --onto <onto> <upstream>`: the commits of `HEAD` that `upstream` does not have go on top of `onto`.
pub fn rebase_onto(repo: &Repository, onto: Oid, upstream: Oid) -> Result<MergeOutcome> {
    ensure!(
        !rebasing(repo) && repo.merging().is_none() && pick_state(repo).is_none(),
        "a rebase, merge, cherry-pick or revert is already in progress"
    );
    let head = repo.head()?.context("there is no commit to rebase")?;
    let plain = onto == upstream;
    if plain && revwalk::is_ancestor(repo, onto, head)? {
        return Ok(MergeOutcome::UpToDate);
    }
    ensure_clean_index(repo, "rebasing")?;
    let who = repo.signature("committer").unwrap_or_else(|_| Signature::now("cascade", "cascade@localhost"));
    if plain && revwalk::is_ancestor(repo, head, onto)? {
        let from = repo.head_flat()?;
        let to = repo.flatten(&repo.commit(&onto)?.tree)?;
        switch_trees(repo, &from, &to, false)?;
        repo.refs.update("HEAD", onto, Some(Some(head)), &who, "rebase (finish): fast-forward")?;
        return Ok(MergeOutcome::FastForward(onto));
    }
    let mut commits: Vec<Oid> = revwalk::log(repo, &[head], &[upstream], None, usize::MAX)?
        .into_iter()
        .filter(|(_, c)| c.parents.len() <= 1)
        .map(|(o, _)| o)
        .collect();
    commits.reverse();
    let name = match repo.refs.head_branch()? {
        Some(b) => format!("refs/heads/{}", b.trim_start_matches("refs/heads/")),
        None => "detached HEAD".into(),
    };
    let dir = rebase_dir(repo);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("head-name"), format!("{name}\n"))?;
    std::fs::write(dir.join("onto"), format!("{onto}\n"))?;
    std::fs::write(dir.join("orig-head"), format!("{head}\n"))?;
    std::fs::write(dir.join("todo"), commits.iter().map(|c| format!("{c}\n")).collect::<String>())?;
    if let Err(e) = detach(repo, onto) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    rebase_run(repo)
}

/// `git rebase --continue`.
pub fn rebase_continue(repo: &Repository) -> Result<MergeOutcome> {
    ensure!(rebasing(repo), "there is no rebase in progress");
    let pending = rebase_dir(repo).join("pending");
    if let Ok(text) = std::fs::read_to_string(&pending) {
        std::fs::write(repo.git_dir.join("CHERRY_PICK_HEAD"), text)?;
        let _ = std::fs::remove_file(&pending);
        continue_pick(repo)?;
    }
    rebase_run(repo)
}

/// `git rebase --skip`: drops the commit that stopped the rebase.
pub fn rebase_skip(repo: &Repository) -> Result<MergeOutcome> {
    ensure!(rebasing(repo), "there is no rebase in progress");
    let _ = std::fs::remove_file(rebase_dir(repo).join("pending"));
    abort_to_head(repo)?;
    rebase_run(repo)
}

/// `git rebase --quit`: forgets the rebase and leaves `HEAD` and the files as they are.
pub fn rebase_quit(repo: &Repository) {
    clear_pick_state(repo);
    let _ = std::fs::remove_dir_all(rebase_dir(repo));
}

/// `git rebase --abort`: the branch and the work tree return to what they were before.
pub fn rebase_abort(repo: &Repository) -> Result<()> {
    ensure!(rebasing(repo), "there is no rebase in progress");
    abort_to_head(repo)?;
    let name = rebase_read(repo, "head-name");
    let orig = Oid::from_hex(&rebase_read(repo, "orig-head"))?;
    if name.starts_with("refs/heads/") {
        repo.refs.set_symbolic("HEAD", &name)?;
    }
    reset(repo, orig, Reset::Hard)?;
    let _ = std::fs::remove_dir_all(rebase_dir(repo));
    Ok(())
}

/// What `git stash push` saves and how.
#[derive(Debug, Clone, Default)]
pub struct StashOptions {
    pub message: Option<String>,
    /// `--include-untracked`: new files go into the stash too and leave the work tree.
    pub untracked: bool,
    /// `--keep-index`: what is staged stays staged and in the work tree.
    pub keep_index: bool,
    /// Only these paths (files or folders) are stashed; empty means everything.
    pub paths: Vec<Vec<u8>>,
}

/// True when `path` is one of the pathspecs or inside one (an empty list matches everything).
pub fn under(path: &[u8], specs: &[Vec<u8>]) -> bool {
    specs.is_empty()
        || specs
            .iter()
            .any(|s| s.is_empty() || path == s.as_slice() || (path.starts_with(s) && path.get(s.len()) == Some(&b'/')))
}

fn flat_entries(flat: &Flat) -> Vec<(&[u8], u32, Oid)> {
    flat.iter().map(|(p, (m, o))| (p.as_slice(), *m, *o)).collect()
}

/// `git stash`: saves the staged and unstaged changes to tracked files as a commit on `refs/stash` and resets to
/// `HEAD`. Returns `None` when there is nothing to save.
pub fn stash_push(repo: &Repository, message: Option<&str>) -> Result<Option<Oid>> {
    stash_push_with(repo, &StashOptions { message: message.map(str::to_string), ..Default::default() })
}

pub fn stash_push_with(repo: &Repository, options: &StashOptions) -> Result<Option<Oid>> {
    let head = repo.head()?.context("there is no commit yet to stash against")?;
    let head_commit = repo.commit(&head)?;
    let index = repo.index()?;
    ensure!(!index.has_conflicts(), "resolve the conflicts before stashing");
    let head_flat = repo.head_flat()?;
    let index_flat: Flat =
        index.entries.iter().filter(|e| e.stage() == 0).map(|e| (e.path.clone(), (e.mode, e.oid))).collect();
    let index_side = index_flat.clone();
    let index_tree = repo.write_tree_from(&flat_entries(&index_side))?;
    // The work tree's version of every chosen tracked file.
    let root = repo.workdir()?.to_path_buf();
    let worktree_options = repo.options();
    let mut work_side = index_flat.clone();
    for entry in index.entries.iter().filter(|e| e.stage() == 0 && under(&e.path, &options.paths)) {
        let full = path_of(&root, &entry.path);
        let Ok(meta) = std::fs::symlink_metadata(&full) else { continue };
        if entry.mode == mode::GITLINK || (entry.stat_matches(&meta) && !index.is_racy(entry)) {
            work_side.insert(entry.path.clone(), (entry.mode, entry.oid));
            continue;
        }
        let data = worktree::read_blob(&full, &meta, &worktree_options)?;
        let oid = repo.odb.write(Kind::Blob, &data)?;
        work_side.insert(entry.path.clone(), (worktree::mode_of(&meta, Some(entry.mode), &worktree_options), oid));
    }
    let work_tree = repo.write_tree_from(&flat_entries(&work_side))?;
    // New files, for `--include-untracked`.
    let mut fresh: Flat = Flat::new();
    if options.untracked {
        for f in crate::status::status(repo)?.files.iter().filter(|f| f.untracked) {
            let path = f.path.as_bytes().to_vec();
            if !under(&path, &options.paths) {
                continue;
            }
            let full = path_of(&root, &path);
            let Ok(meta) = std::fs::symlink_metadata(&full) else { continue };
            let data = worktree::read_blob(&full, &meta, &worktree_options)?;
            let oid = repo.odb.write(Kind::Blob, &data)?;
            fresh.insert(path, (worktree::mode_of(&meta, None, &worktree_options), oid));
        }
    }
    if work_tree == head_commit.tree && index_tree == head_commit.tree && fresh.is_empty() {
        return Ok(None);
    }
    let who = repo.signature("committer")?;
    let branch = repo.branch()?.unwrap_or_else(|| "(no branch)".into());
    let summary = format!("{} {}", head.short(7), head_commit.subject());
    let save = |tree: Oid, parents: Vec<Oid>, message: String| -> Result<Oid> {
        let commit = Commit { tree, parents, author: who.clone(), committer: who.clone(), extra: Vec::new(), message };
        repo.odb.write(Kind::Commit, &commit.write())
    };
    let index_oid = save(index_tree, vec![head], format!("index on {branch}: {summary}\n"))?;
    let mut parents = vec![head, index_oid];
    if !fresh.is_empty() {
        let tree = repo.write_tree_from(&flat_entries(&fresh))?;
        parents.push(save(tree, Vec::new(), format!("untracked files on {branch}: {summary}\n"))?);
    }
    let text = match &options.message {
        Some(m) => format!("On {branch}: {m}"),
        None => format!("WIP on {branch}: {summary}"),
    };
    let oid = save(work_tree, parents, text.clone())?;
    repo.refs.update("refs/stash", oid, None, &who, text.trim())?;
    if options.paths.is_empty() {
        reset(repo, head, Reset::Hard)?;
        if options.keep_index {
            switch_trees(repo, &head_flat, &index_flat, false)?;
        }
    } else {
        let mut index = repo.index()?;
        let mut chosen: Vec<Vec<u8>> =
            index.entries.iter().filter(|e| under(&e.path, &options.paths)).map(|e| e.path.clone()).collect();
        chosen.extend(head_flat.keys().filter(|p| under(p, &options.paths)).cloned());
        chosen.sort();
        chosen.dedup();
        for path in chosen {
            match head_flat.get(&path) {
                Some((m, oid)) => {
                    let data = repo.odb.read_kind(oid, Kind::Blob)?;
                    let meta = worktree::write_file(&root, &path, *m, &data, &worktree_options)?;
                    let mut entry = Entry { mode: *m, oid: *oid, path: path.clone(), ..Entry::default() };
                    entry.set_stat(&meta);
                    index.add(entry);
                }
                None => {
                    index.remove_path(&path);
                    worktree::remove_file(&root, &path)?;
                }
            }
        }
        index.write(&repo.index_path())?;
    }
    for path in fresh.keys() {
        worktree::remove_file(&root, path)?;
    }
    Ok(Some(oid))
}

/// The commit of `stash@{n}`.
pub fn stash_at(repo: &Repository, n: usize) -> Result<Oid> {
    repo.refs.reflog("refs/stash").get(n).map(|(_, new, _)| *new).with_context(|| format!("there is no stash@{{{n}}}"))
}

/// `git stash apply [--index] stash@{n}`: puts the stash's changes on the work tree (as unstaged changes, or with the
/// index as it was when `index` is set) and keeps the stash.
pub fn stash_apply(repo: &Repository, n: usize, index: bool) -> Result<MergeOutcome> {
    let stash = stash_at(repo, n)?;
    let stash_commit = repo.commit(&stash)?;
    let base = *stash_commit.parents.first().context("the stash is damaged")?;
    let base_flat = repo.flatten(&repo.commit(&base)?.tree)?;
    let ours = repo.head_flat()?;
    let theirs = repo.flatten(&stash_commit.tree)?;
    let TreeMerge { clean, conflicts } =
        merge::merge_trees(repo, &base_flat, &ours, &theirs, "Updated upstream", "Stashed changes")?;
    let fresh = match stash_commit.parents.get(2) {
        Some(c) => repo.flatten(&repo.commit(c)?.tree)?,
        None => Flat::new(),
    };
    let root = repo.workdir()?.to_path_buf();
    for path in fresh.keys() {
        ensure!(
            std::fs::symlink_metadata(path_of(&root, path)).is_err(),
            "{} already exists, so the untracked files of the stash cannot come back",
            String::from_utf8_lossy(path)
        );
    }
    switch_trees(repo, &ours, &clean, false)?;
    if !conflicts.is_empty() {
        return Ok(MergeOutcome::Conflicts(record_conflicts(repo, &conflicts)?));
    }
    // The changes come back unstaged: the index returns to HEAD for the files the stash touched.
    let touched: Vec<String> = clean
        .keys()
        .chain(ours.keys())
        .filter(|p| clean.get(*p) != ours.get(*p))
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    if !touched.is_empty() {
        unstage(repo, &touched)?;
    }
    if index && let Some(side) = stash_commit.parents.get(1) {
        let staged = repo.flatten(&repo.commit(side)?.tree)?;
        let mut file = repo.index()?;
        for path in staged.keys().chain(base_flat.keys()).filter(|p| staged.get(*p) != base_flat.get(*p)) {
            match staged.get(path) {
                Some((m, oid)) => file.add(Entry { mode: *m, oid: *oid, path: path.clone(), ..Entry::default() }),
                None => {
                    file.remove_path(path);
                }
            }
        }
        file.write(&repo.index_path())?;
    }
    let options = repo.options();
    for (path, (m, oid)) in &fresh {
        let data = repo.odb.read_kind(oid, Kind::Blob)?;
        worktree::write_file(&root, path, *m, &data, &options)?;
    }
    Ok(MergeOutcome::Merged(stash))
}

/// `git stash drop stash@{n}`: removes that entry of the stash's log; the newest left becomes `refs/stash`.
pub fn stash_drop(repo: &Repository, n: usize) -> Result<()> {
    let entries = repo.refs.reflog("refs/stash").len();
    ensure!(n < entries, "there is no stash@{{{n}}}");
    let path = repo.common_dir.join("logs").join("refs").join("stash");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<&str> = text.lines().collect();
    lines.remove(lines.len() - 1 - n);
    match lines.last().and_then(|l| Oid::from_hex(l.get(41..81)?).ok()) {
        Some(newest) => {
            std::fs::write(&path, lines.iter().map(|l| format!("{l}\n")).collect::<String>())?;
            crate::refs::Lock::take(&repo.common_dir.join("refs").join("stash"))?
                .commit(format!("{newest}\n").as_bytes())?;
        }
        None => repo.refs.delete("refs/stash")?,
    }
    Ok(())
}

/// `git stash pop`: applies `stash@{n}` and drops it.
pub fn stash_pop_n(repo: &Repository, n: usize, index: bool) -> Result<MergeOutcome> {
    let outcome = stash_apply(repo, n, index)?;
    if !matches!(outcome, MergeOutcome::Conflicts(_)) {
        stash_drop(repo, n)?;
    }
    Ok(outcome)
}

/// `git stash pop`: applies the newest stash on the work tree (as unstaged changes) and drops it.
pub fn stash_pop(repo: &Repository) -> Result<MergeOutcome> {
    stash_pop_n(repo, 0, false)
}

/// `git stash branch <name> stash@{n}`: a branch at the commit the stash was made on, with the stash applied there.
pub fn stash_branch(repo: &Repository, name: &str, n: usize) -> Result<()> {
    let stash = stash_at(repo, n)?;
    let base = *repo.commit(&stash)?.parents.first().context("the stash is damaged")?;
    create_branch(repo, name, Some(base), false)?;
    switch(repo, name, false)?;
    stash_pop_n(repo, n, true)?;
    Ok(())
}
