//! Walking history: commits newest first (by committer date, as `git log` shows them), leaving out what a hidden set
//! reaches (`a..b`), following a path with git's history simplification, and the merge base and ahead/behind counts,
//! found by painting both sides at once and stopping as soon as only shared history is left.

use crate::object::Commit;
use crate::oid::Oid;
use crate::repo::Repository;
use anyhow::Result;
use std::collections::{BinaryHeap, HashMap, HashSet};

#[derive(PartialEq, Eq)]
struct Queued {
    time: i64,
    seq: u64,
    oid: Oid,
}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Newest first; among equal times, the one queued first.
        self.time.cmp(&other.time).then(other.seq.cmp(&self.seq))
    }
}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Commits reachable from `from` and not from `hide`, newest first, at most `limit`. With `path`, only commits that
/// changed it, following the parent that kept it unchanged through a merge (git's default simplification).
pub fn log(
    repo: &Repository,
    from: &[Oid],
    hide: &[Oid],
    path: Option<&[u8]>,
    limit: usize,
) -> Result<Vec<(Oid, Commit)>> {
    let hidden = if hide.is_empty() { HashSet::new() } else { reachable(repo, hide, from)? };
    let mut seen: HashSet<Oid> = HashSet::new();
    let mut queue = BinaryHeap::new();
    let mut seq = 0;
    for oid in from {
        if seen.insert(*oid) && !hidden.contains(oid) {
            let commit = repo.commit(oid)?;
            queue.push(Queued { time: commit.committer.time, seq, oid: *oid });
            seq += 1;
        }
    }
    let mut out = Vec::new();
    let mut cache: HashMap<Oid, Commit> = HashMap::new();
    while let Some(Queued { oid, .. }) = queue.pop() {
        if out.len() >= limit {
            break;
        }
        let commit = match cache.remove(&oid) {
            Some(c) => c,
            None => repo.commit(&oid)?,
        };
        let mut follow: Vec<Oid> = commit.parents.clone();
        let mut show = true;
        if let Some(path) = path {
            let mine = repo.entry_at(&commit.tree, path)?;
            let mut same_parent = None;
            let mut parents_differ = 0;
            for parent in &commit.parents {
                let parent_commit = repo.commit(parent)?;
                let theirs = repo.entry_at(&parent_commit.tree, path)?;
                if theirs.map(|t| t.1) == mine.map(|m| m.1) {
                    if same_parent.is_none() {
                        same_parent = Some(*parent);
                    }
                } else {
                    parents_differ += 1;
                }
                cache.insert(*parent, parent_commit);
            }
            if let Some(parent) = same_parent {
                // Unchanged from this parent: not shown, and only its history matters for the path.
                show = false;
                follow = vec![parent];
            } else if commit.parents.is_empty() {
                show = mine.is_some();
            } else {
                show = parents_differ > 0;
            }
        }
        for parent in follow {
            if seen.insert(parent) && !hidden.contains(&parent) {
                let time = match cache.get(&parent) {
                    Some(c) => c.committer.time,
                    None => {
                        let c = repo.commit(&parent)?;
                        let t = c.committer.time;
                        cache.insert(parent, c);
                        t
                    }
                };
                queue.push(Queued { time, seq, oid: parent });
                seq += 1;
            }
        }
        if show {
            out.push((oid, commit));
        }
    }
    Ok(out)
}

/// Everything reachable from `tips`. `stop_at` helps nothing here but documents intent: hidden sets are usually small
/// compared with the history, so the walk is plain.
fn reachable(repo: &Repository, tips: &[Oid], _stop_at: &[Oid]) -> Result<HashSet<Oid>> {
    let mut seen: HashSet<Oid> = HashSet::new();
    let mut stack: Vec<Oid> = tips.to_vec();
    while let Some(oid) = stack.pop() {
        if !seen.insert(oid) {
            continue;
        }
        if let Ok(commit) = repo.commit(&oid) {
            stack.extend(commit.parents);
        }
    }
    Ok(seen)
}

const LEFT: u8 = 1;
const RIGHT: u8 = 2;
const STALE: u8 = 4;

/// Paints history from `left` and `right` until only commits both reach are left in the queue. Returns each commit's
/// flags.
fn paint(repo: &Repository, left: &[Oid], right: &[Oid]) -> Result<HashMap<Oid, u8>> {
    let mut flags: HashMap<Oid, u8> = HashMap::new();
    let mut queue = BinaryHeap::new();
    let mut seq = 0;
    for (tips, flag) in [(left, LEFT), (right, RIGHT)] {
        for oid in tips {
            let entry = flags.entry(*oid).or_default();
            *entry |= flag;
            let commit = repo.commit(oid)?;
            queue.push(Queued { time: commit.committer.time, seq, oid: *oid });
            seq += 1;
        }
    }
    let mut queued_once: HashSet<Oid> = HashSet::new();
    while let Some(Queued { oid, .. }) = queue.pop() {
        let mine = flags[&oid];
        // Stop when every queued commit is reached from both sides.
        let commit = repo.commit(&oid)?;
        let mut pass = mine & (LEFT | RIGHT);
        if pass == (LEFT | RIGHT) {
            pass |= STALE;
        }
        for parent in commit.parents {
            let entry = flags.entry(parent).or_default();
            let before = *entry;
            *entry |= pass;
            if *entry != before || !queued_once.contains(&parent) {
                queued_once.insert(parent);
                let time = repo.commit(&parent)?.committer.time;
                queue.push(Queued { time, seq, oid: parent });
                seq += 1;
            }
        }
        if queue.iter().all(|q| flags.get(&q.oid).is_some_and(|f| f & STALE != 0)) {
            break;
        }
    }
    Ok(flags)
}

/// How many commits `local` has that `upstream` lacks, and the other way round.
pub fn ahead_behind(repo: &Repository, local: Oid, upstream: Oid) -> Result<(u32, u32)> {
    if local == upstream {
        return Ok((0, 0));
    }
    let flags = paint(repo, &[local], &[upstream])?;
    let ahead = flags.values().filter(|f| **f & (LEFT | RIGHT) == LEFT).count() as u32;
    let behind = flags.values().filter(|f| **f & (LEFT | RIGHT) == RIGHT).count() as u32;
    Ok((ahead, behind))
}

/// The best common ancestors of two commits (usually one).
pub fn merge_bases(repo: &Repository, a: Oid, b: Oid) -> Result<Vec<Oid>> {
    if a == b {
        return Ok(vec![a]);
    }
    let flags = paint(repo, &[a], &[b])?;
    let common: Vec<Oid> = flags
        .iter()
        .filter(|(_, f)| **f & (LEFT | RIGHT) == (LEFT | RIGHT) && **f & STALE == 0)
        .map(|(o, _)| *o)
        .collect();
    // A common commit reached through another common commit is not a best one.
    let mut best = Vec::new();
    for candidate in &common {
        let others: Vec<Oid> = common.iter().filter(|o| *o != candidate).copied().collect();
        if others.is_empty() || !is_ancestor_of_any(repo, *candidate, &others)? {
            best.push(*candidate);
        }
    }
    best.sort();
    Ok(best)
}

pub fn merge_base(repo: &Repository, a: Oid, b: Oid) -> Result<Option<Oid>> {
    let bases = merge_bases(repo, a, b)?;
    // Several best bases: like git without recursion, take the newest.
    let mut best: Option<(i64, Oid)> = None;
    for base in bases {
        let time = repo.commit(&base)?.committer.time;
        if best.is_none_or(|(t, _)| time > t) {
            best = Some((time, base));
        }
    }
    Ok(best.map(|(_, o)| o))
}

/// True when `ancestor` is reachable from `descendant`.
pub fn is_ancestor(repo: &Repository, ancestor: Oid, descendant: Oid) -> Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    Ok(merge_bases(repo, ancestor, descendant)?.contains(&ancestor))
}

fn is_ancestor_of_any(repo: &Repository, oid: Oid, others: &[Oid]) -> Result<bool> {
    let floor = repo.commit(&oid)?.committer.time;
    let mut seen = HashSet::new();
    let mut stack: Vec<Oid> = others.to_vec();
    while let Some(current) = stack.pop() {
        if !seen.insert(current) {
            continue;
        }
        let commit = repo.commit(&current)?;
        for parent in commit.parents {
            if parent == oid {
                return Ok(true);
            }
            // Older than the candidate (allowing for clock skew) cannot lead to it.
            if repo.commit(&parent)?.committer.time + 86_400 >= floor {
                stack.push(parent);
            }
        }
    }
    Ok(false)
}
