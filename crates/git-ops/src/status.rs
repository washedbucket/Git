//! `git status`: what is staged (the index against `HEAD`), what is changed but not staged (the work tree against the
//! index), what is untracked, and what is in conflict, with the branch, its upstream and how far apart they are.
//! Files whose stat data still matches the index are not read; the index is refreshed afterwards so the next status
//! is faster, as git does.

use crate::diff::{self, FileChange, Side};
use crate::index::{Entry, Index};
use crate::object::{Kind, mode};
use crate::oid::Oid;
use crate::repo::{Flat, Repository};
use crate::worktree::{self, path_of};
use anyhow::Result;
use serde::Serialize;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileStatus {
    pub path: String,
    /// The staged change: `.` none, `A` added, `M` modified, `D` deleted, `R` renamed, `T` type changed, `U` conflict.
    pub staged: char,
    /// The unstaged change, with the same letters.
    pub changed: char,
    pub untracked: bool,
    pub conflicted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Status {
    pub branch: Option<String>,
    pub head: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub files: Vec<FileStatus>,
}

fn kind_change(old: u32, new: u32) -> char {
    if (old == mode::SYMLINK) != (new == mode::SYMLINK) || (old == mode::GITLINK) != (new == mode::GITLINK) {
        'T'
    } else {
        'M'
    }
}

/// What is different between the index and the work tree, for the stage-0 entries. Also returns entries whose stat
/// data should be refreshed because their content turned out unchanged.
pub fn worktree_changes(
    repo: &Repository,
    index: &Index,
) -> Result<(Vec<(usize, char)>, Vec<(usize, std::fs::Metadata)>)> {
    let root = repo.workdir()?;
    let options = repo.options();
    let examine = |first: usize, part: &[Entry]| -> Result<(Vec<(usize, char)>, Vec<(usize, std::fs::Metadata)>)> {
        let mut changed = Vec::new();
        let mut refresh = Vec::new();
        for (i, entry) in (first..).zip(part) {
            if entry.stage() != 0 || entry.extended & crate::index::SKIP_WORKTREE != 0 {
                continue;
            }
            let path = path_of(root, &entry.path);
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(_) => {
                    changed.push((i, 'D'));
                    continue;
                }
            };
            if entry.mode == mode::GITLINK {
                // A submodule: its own repository decides; only its presence is checked here.
                if !meta.is_dir() {
                    changed.push((i, 'T'));
                }
                continue;
            }
            if meta.is_dir() {
                changed.push((i, 'D'));
                continue;
            }
            let file_mode = worktree::mode_of(&meta, Some(entry.mode), &options);
            if entry.stat_matches(&meta) && !index.is_racy(entry) && file_mode == entry.mode {
                continue;
            }
            if file_mode != entry.mode && (file_mode == mode::SYMLINK || entry.mode == mode::SYMLINK) {
                changed.push((i, 'T'));
                continue;
            }
            let resized = options.autocrlf == worktree::Crlf::False
                && file_mode == mode::FILE
                && entry.size != 0
                && entry.size != meta.len() as u32;
            if resized {
                changed.push((i, 'M'));
                continue;
            }
            let data = worktree::read_blob(&path, &meta, &options)?;
            if Oid::hash("blob", &data) != entry.oid || file_mode != entry.mode {
                changed.push((i, 'M'));
            } else {
                refresh.push((i, meta));
            }
        }
        Ok((changed, refresh))
    };
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()) * 2;
    let share = index.entries.len().div_ceil(threads).max(256);
    if index.entries.len() <= share {
        return examine(0, &index.entries);
    }
    std::thread::scope(|scope| {
        let examine = &examine;
        let running: Vec<_> = index
            .entries
            .chunks(share)
            .enumerate()
            .map(|(number, part)| scope.spawn(move || examine(number * share, part)))
            .collect();
        let mut changed = Vec::new();
        let mut refresh = Vec::new();
        for thread in running {
            let (some, fresh) = thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
            changed.extend(some);
            refresh.extend(fresh);
        }
        Ok((changed, refresh))
    })
}

/// The tracked paths `commit -a` has to look at: changed or gone in the work tree, and every submodule (its checked
/// out commit is not part of the stat comparison).
pub fn updated_paths(repo: &Repository) -> Result<Vec<String>> {
    let index = repo.index()?;
    let (changed, _) = worktree_changes(repo, &index)?;
    let mut picked: std::collections::BTreeSet<usize> = changed.into_iter().map(|(i, _)| i).collect();
    picked.extend((0..index.entries.len()).filter(|&i| {
        let entry = &index.entries[i];
        entry.stage() == 0 && entry.mode == mode::GITLINK
    }));
    Ok(picked.into_iter().map(|i| index.entries[i].path_str()).collect())
}

/// Whether the index differs from `HEAD`, without looking at the work tree.
pub fn anything_staged(repo: &Repository) -> Result<bool> {
    let index = repo.index()?;
    let head: Flat = repo.head_flat()?;
    Ok(index.entries.len() != head.len()
        || index
            .entries
            .iter()
            .any(|e| e.stage() != 0 || head.get(&e.path).is_none_or(|(m, oid)| *oid != e.oid || *m != e.mode)))
}

pub fn status(repo: &Repository) -> Result<Status> {
    let mut index = repo.index()?;
    let head = repo.head()?;
    let head_flat: Flat = repo.head_flat()?;
    let mut by_path: std::collections::BTreeMap<String, FileStatus> = std::collections::BTreeMap::new();
    let entry_for = |by_path: &mut std::collections::BTreeMap<String, FileStatus>, path: &[u8]| -> String {
        let key = String::from_utf8_lossy(path).into_owned();
        by_path.entry(key.clone()).or_insert_with(|| FileStatus {
            path: key.clone(),
            staged: '.',
            changed: '.',
            untracked: false,
            conflicted: false,
            from: None,
        });
        key
    };
    // Conflicts: the stages present give the two letters git shows.
    let mut i = 0;
    while i < index.entries.len() {
        let entry = &index.entries[i];
        if entry.stage() == 0 {
            i += 1;
            continue;
        }
        let path = entry.path.clone();
        let mut stages = 0u8;
        while i < index.entries.len() && index.entries[i].path == path {
            stages |= 1 << index.entries[i].stage();
            i += 1;
        }
        let (x, y) = match stages >> 1 {
            0b111 => ('U', 'U'),
            0b110 => ('A', 'A'),
            0b011 => ('U', 'D'),
            0b101 => ('D', 'U'),
            0b010 => ('A', 'U'),
            0b100 => ('U', 'A'),
            _ => ('D', 'D'),
        };
        let key = entry_for(&mut by_path, &path);
        let file = by_path.get_mut(&key).expect("just added");
        file.staged = x;
        file.changed = y;
        file.conflicted = true;
    }
    // Staged: the index against HEAD.
    let mut added = Vec::new();
    let mut deleted = Vec::new();
    for entry in index.entries.iter().filter(|e| e.stage() == 0) {
        match head_flat.get(&entry.path) {
            None => added.push(entry.path.clone()),
            Some((m, oid)) if *oid != entry.oid || *m != entry.mode => {
                let key = entry_for(&mut by_path, &entry.path);
                by_path.get_mut(&key).expect("just added").staged =
                    if *oid == entry.oid { 'M' } else { kind_change(*m, entry.mode) };
            }
            _ => {}
        }
    }
    for path in head_flat.keys() {
        if !index.contains(path) {
            deleted.push(path.clone());
        }
    }
    // Exact renames among the staged changes.
    let mut renamed_from = std::collections::HashMap::new();
    for new in &added {
        let oid = index.get(new).map(|e| e.oid);
        if let Some(pos) = deleted.iter().position(|d| head_flat.get(d).map(|x| x.1) == oid) {
            renamed_from.insert(new.clone(), deleted.remove(pos));
        }
    }
    for path in added {
        let key = entry_for(&mut by_path, &path);
        let file = by_path.get_mut(&key).expect("just added");
        match renamed_from.get(&path) {
            Some(from) => {
                file.staged = 'R';
                file.from = Some(String::from_utf8_lossy(from).into_owned());
            }
            None => file.staged = 'A',
        }
    }
    for path in deleted {
        let key = entry_for(&mut by_path, &path);
        by_path.get_mut(&key).expect("just added").staged = 'D';
    }
    if repo.workdir.is_some() {
        // The untracked walk and the stat pass are independent, so they run side by side.
        let root = repo.workdir()?;
        let mut ignore = repo.ignore();
        let (changes, walked) = std::thread::scope(|scope| {
            let walker = scope.spawn(|| worktree::untracked(root, &index, &mut ignore));
            let changes = worktree_changes(repo, &index);
            (changes, walker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
        });
        let (changed, refresh) = changes?;
        for (i, letter) in changed {
            let key = entry_for(&mut by_path, &index.entries[i].path.clone());
            by_path.get_mut(&key).expect("just added").changed = letter;
        }
        for found in walked? {
            let mut path = String::from_utf8_lossy(&found.path).into_owned();
            if found.nested_repo {
                path.push('/');
            }
            by_path.insert(
                path.clone(),
                FileStatus { path, staged: '.', changed: '?', untracked: true, conflicted: false, from: None },
            );
        }
        // Remember the stat data of files that were read and found unchanged, so they are not read next time.
        if !refresh.is_empty() {
            for (i, meta) in &refresh {
                index.entries[*i].set_stat(meta);
            }
            let _ = index.write(&repo.index_path());
        }
    }
    let branch = repo.branch()?;
    let mut status = Status {
        branch: branch.clone(),
        head: head.map(|h| h.hex()),
        files: by_path.into_values().collect(),
        ..Status::default()
    };
    if let Some(branch) = branch
        && let Some(upstream) = repo.upstream(&branch)
    {
        status.upstream = Some(
            upstream
                .strip_prefix("refs/remotes/")
                .or_else(|| upstream.strip_prefix("refs/heads/"))
                .unwrap_or(&upstream)
                .to_string(),
        );
        if let (Some(local), Ok(Some(remote))) = (head, repo.refs.resolve(&upstream)) {
            let (ahead, behind) = crate::revwalk::ahead_behind(repo, local, remote)?;
            status.ahead = ahead;
            status.behind = behind;
        }
    }
    Ok(status)
}

/// Sides of a diff, read lazily.
fn blob_side(repo: &Repository, file_mode: u32, oid: Oid) -> Result<Side> {
    let data = if file_mode == mode::GITLINK {
        format!("Subproject commit {oid}\n").into_bytes()
    } else {
        repo.odb.read_kind(&oid, Kind::Blob)?
    };
    Ok(Side { mode: file_mode, oid, data })
}

fn worktree_side(repo: &Repository, path: &[u8], old_mode: Option<u32>) -> Result<Option<Side>> {
    let root = repo.workdir()?;
    let full = path_of(root, path);
    let Ok(meta) = std::fs::symlink_metadata(&full) else { return Ok(None) };
    if meta.is_dir() {
        return Ok(None);
    }
    let options = repo.options();
    let data = worktree::read_blob(&full, &meta, &options)?;
    let oid = Oid::hash("blob", &data);
    Ok(Some(Side { mode: worktree::mode_of(&meta, old_mode, &options), oid, data }))
}

fn matches_paths(path: &[u8], paths: &[Vec<u8>]) -> bool {
    paths.is_empty()
        || paths
            .iter()
            .any(|p| path == p.as_slice() || (path.starts_with(p) && path.get(p.len()) == Some(&b'/')) || p.is_empty())
}

/// What to compare.
pub enum Target {
    /// The index against the work tree (`git diff`).
    WorktreeAgainstIndex,
    /// A tree against the index (`git diff --cached`, the tree being `HEAD`'s).
    IndexAgainstTree(Option<Oid>),
    /// A tree against the work tree (`git diff <commit>`), for tracked files.
    WorktreeAgainstTree(Option<Oid>),
    /// Two trees (`git diff a b`, `git show`).
    Trees(Option<Oid>, Option<Oid>),
}

/// The changed files between the two sides of `target`, limited to `paths` (files or folders) when given.
pub fn changes(repo: &Repository, target: Target, paths: &[Vec<u8>], renames: bool) -> Result<Vec<FileChange>> {
    let flat = |tree: Option<Oid>| -> Result<Flat> {
        tree.map(|t| repo.flatten(&t)).transpose().map(Option::unwrap_or_default)
    };
    let mut out = Vec::new();
    let mut push = |path: &[u8], old: Option<Side>, new: Option<Side>| {
        if old.as_ref().map(|s| (s.mode, s.oid)) != new.as_ref().map(|s| (s.mode, s.oid)) {
            out.push(FileChange {
                path: String::from_utf8_lossy(path).into_owned(),
                old_path: None,
                old,
                new,
                similarity: None,
            });
        }
    };
    match target {
        Target::Trees(a, b) => {
            let (a, b) = (flat(a)?, flat(b)?);
            let mut all: Vec<&Vec<u8>> = a.keys().chain(b.keys()).filter(|p| matches_paths(p, paths)).collect();
            all.sort();
            all.dedup();
            for path in all {
                let old = a.get(path).map(|(m, o)| blob_side(repo, *m, *o)).transpose()?;
                let new = b.get(path).map(|(m, o)| blob_side(repo, *m, *o)).transpose()?;
                push(path, old, new);
            }
        }
        Target::IndexAgainstTree(tree) => {
            let (a, index) = (flat(tree)?, repo.index()?);
            let mut all: Vec<Vec<u8>> = a
                .keys()
                .cloned()
                .chain(index.entries.iter().filter(|e| e.stage() == 0).map(|e| e.path.clone()))
                .filter(|p| matches_paths(p, paths))
                .collect();
            all.sort();
            all.dedup();
            for path in all {
                let old = a.get(&path).map(|(m, o)| blob_side(repo, *m, *o)).transpose()?;
                let new = index.get(&path).map(|e| blob_side(repo, e.mode, e.oid)).transpose()?;
                push(&path, old, new);
            }
        }
        Target::WorktreeAgainstIndex => {
            let index = repo.index()?;
            let (changed, _) = worktree_changes(repo, &index)?;
            for (i, _) in changed {
                let entry = &index.entries[i];
                if !matches_paths(&entry.path, paths) {
                    continue;
                }
                let old = Some(blob_side(repo, entry.mode, entry.oid)?);
                let new = worktree_side(repo, &entry.path, Some(entry.mode))?;
                push(&entry.path.clone(), old, new);
            }
        }
        Target::WorktreeAgainstTree(tree) => {
            let (a, index) = (flat(tree)?, repo.index()?);
            let (changed, _) = worktree_changes(repo, &index)?;
            let dirty: std::collections::HashSet<&[u8]> =
                changed.iter().map(|(i, _)| index.entries[*i].path.as_slice()).collect();
            let mut all: Vec<Vec<u8>> = a
                .keys()
                .cloned()
                .chain(index.entries.iter().filter(|e| e.stage() == 0).map(|e| e.path.clone()))
                .filter(|p| matches_paths(p, paths))
                .collect();
            all.sort();
            all.dedup();
            for path in all {
                let old = a.get(&path).map(|(m, o)| blob_side(repo, *m, *o)).transpose()?;
                let new = match index.get(&path) {
                    // Unchanged on disk: the index's blob is the file's content, without reading the file.
                    Some(entry) if !dirty.contains(path.as_slice()) => Some(blob_side(repo, entry.mode, entry.oid)?),
                    Some(entry) => worktree_side(repo, &path, Some(entry.mode))?,
                    None => None,
                };
                push(&path, old, new);
            }
        }
    }
    if renames {
        diff::detect_renames(&mut out, 50);
    }
    Ok(out)
}
