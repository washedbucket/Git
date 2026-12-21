//! Three-way merges: of text, line by line against the common ancestor (changes on one side are taken, the same
//! change on both is taken once, different changes to the same lines become a conflict with git's markers), and of
//! trees, file by file, with the cases git distinguishes (added on both sides, deleted on one and changed on the other).

use crate::diff::{Change, changes, diff_lines, lines};
use crate::object::{Kind, mode};
use crate::oid::Oid;
use crate::repo::{Flat, Repository};
use anyhow::Result;

pub struct Merged {
    pub data: Vec<u8>,
    pub conflicts: usize,
}

/// The lines a side has for the base region `start..end`, given that side's changes inside it.
fn side_text(base: &[&[u8]], side: &[&[u8]], group: &[Change], start: usize, end: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = start;
    for change in group {
        for line in &base[at..change.a_start] {
            out.extend_from_slice(line);
        }
        for line in &side[change.b_start..change.b_start + change.b_len] {
            out.extend_from_slice(line);
        }
        at = change.a_start + change.a_len;
    }
    for line in &base[at..end] {
        out.extend_from_slice(line);
    }
    out
}

pub fn merge_text(base: &[u8], ours: &[u8], theirs: &[u8], ours_label: &str, theirs_label: &str) -> Merged {
    let (b, o, t) = (lines(base), lines(ours), lines(theirs));
    let ours_changes = changes(&diff_lines(&b, &o));
    let theirs_changes = changes(&diff_lines(&b, &t));
    let mut out = Vec::with_capacity(ours.len().max(theirs.len()));
    let mut conflicts = 0;
    let (mut oi, mut ti, mut at) = (0, 0, 0);
    loop {
        let next_o = ours_changes.get(oi).map(|c| c.a_start);
        let next_t = theirs_changes.get(ti).map(|c| c.a_start);
        let start = match (next_o, next_t) {
            (None, None) => break,
            (Some(x), None) | (None, Some(x)) => x,
            (Some(x), Some(y)) => x.min(y),
        };
        for line in &b[at..start] {
            out.extend_from_slice(line);
        }
        // Gather every change from either side that overlaps or touches the region.
        let mut end = start;
        let (o_from, t_from) = (oi, ti);
        loop {
            let mut grew = false;
            while let Some(c) = ours_changes.get(oi).filter(|c| c.a_start <= end) {
                end = end.max(c.a_start + c.a_len);
                oi += 1;
                grew = true;
            }
            while let Some(c) = theirs_changes.get(ti).filter(|c| c.a_start <= end) {
                end = end.max(c.a_start + c.a_len);
                ti += 1;
                grew = true;
            }
            if !grew {
                break;
            }
        }
        let (og, tg) = (&ours_changes[o_from..oi], &theirs_changes[t_from..ti]);
        let ours_text = side_text(&b, &o, og, start, end);
        let theirs_text = side_text(&b, &t, tg, start, end);
        if tg.is_empty() || ours_text == theirs_text {
            out.extend_from_slice(&ours_text);
        } else if og.is_empty() {
            out.extend_from_slice(&theirs_text);
        } else {
            conflicts += 1;
            out.extend_from_slice(format!("<<<<<<< {ours_label}\n").as_bytes());
            out.extend_from_slice(&ours_text);
            if !ours_text.is_empty() && !ours_text.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(b"=======\n");
            out.extend_from_slice(&theirs_text);
            if !theirs_text.is_empty() && !theirs_text.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(format!(">>>>>>> {theirs_label}\n").as_bytes());
        }
        at = end;
    }
    for line in &b[at..] {
        out.extend_from_slice(line);
    }
    Merged { data: out, conflicts }
}

/// A path the tree merge could not settle.
#[derive(Debug, Clone)]
pub struct Conflict {
    pub path: Vec<u8>,
    pub base: Option<(u32, Oid)>,
    pub ours: Option<(u32, Oid)>,
    pub theirs: Option<(u32, Oid)>,
    /// What to leave in the work tree (with conflict markers for text).
    pub worktree: Option<(u32, Vec<u8>)>,
}

pub struct TreeMerge {
    /// The merged files that are settled.
    pub clean: Flat,
    pub conflicts: Vec<Conflict>,
}

pub fn merge_trees(
    repo: &Repository,
    base: &Flat,
    ours: &Flat,
    theirs: &Flat,
    ours_label: &str,
    theirs_label: &str,
) -> Result<TreeMerge> {
    let mut paths: Vec<&Vec<u8>> = base.keys().chain(ours.keys()).chain(theirs.keys()).collect();
    paths.sort();
    paths.dedup();
    let mut clean = Flat::new();
    let mut conflicts = Vec::new();
    for path in paths {
        let (b, o, t) = (base.get(path).copied(), ours.get(path).copied(), theirs.get(path).copied());
        let settled = if o == t {
            o
        } else if o == b {
            t
        } else if t == b {
            o
        } else {
            match (o, t) {
                (Some((om, oo)), Some((tm, to)))
                    if mode::is_blob(om) && mode::is_blob(tm) && om != mode::SYMLINK && tm != mode::SYMLINK =>
                {
                    let read = |oid: Oid| repo.odb.read_kind(&oid, Kind::Blob);
                    let base_data = match b {
                        Some((_, bo)) => read(bo)?,
                        None => Vec::new(),
                    };
                    let (ours_data, theirs_data) = (read(oo)?, read(to)?);
                    // The mode: whichever side changed it.
                    let merged_mode = match b {
                        Some((bm, _)) if om == bm => tm,
                        _ => om,
                    };
                    let text = crate::worktree::is_text(&base_data)
                        && crate::worktree::is_text(&ours_data)
                        && crate::worktree::is_text(&theirs_data);
                    if text {
                        let merged = merge_text(&base_data, &ours_data, &theirs_data, ours_label, theirs_label);
                        if merged.conflicts == 0 {
                            let oid = repo.odb.write(Kind::Blob, &merged.data)?;
                            Some((merged_mode, oid))
                        } else {
                            conflicts.push(Conflict {
                                path: path.clone(),
                                base: b,
                                ours: o,
                                theirs: t,
                                worktree: Some((merged_mode, merged.data)),
                            });
                            continue;
                        }
                    } else {
                        conflicts.push(Conflict {
                            path: path.clone(),
                            base: b,
                            ours: o,
                            theirs: t,
                            worktree: Some((om, ours_data)),
                        });
                        continue;
                    }
                }
                _ => {
                    // Deleted on one side and changed on the other, or a link or submodule changed both ways: the
                    // surviving side's file stays in the work tree for the user to decide.
                    let keep = o.or(t);
                    let worktree = match keep {
                        Some((m, oid)) if m != mode::GITLINK => Some((m, repo.odb.read_kind(&oid, Kind::Blob)?)),
                        _ => None,
                    };
                    conflicts.push(Conflict { path: path.clone(), base: b, ours: o, theirs: t, worktree });
                    continue;
                }
            }
        };
        if let Some(entry) = settled {
            clean.insert(path.clone(), entry);
        }
    }
    Ok(TreeMerge { clean, conflicts })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separate_changes_merge_cleanly() {
        let base = b"one\ntwo\nthree\nfour\nfive\n";
        let ours = b"ONE\ntwo\nthree\nfour\nfive\n";
        let theirs = b"one\ntwo\nthree\nfour\nFIVE\n";
        let merged = merge_text(base, ours, theirs, "ours", "theirs");
        assert_eq!(merged.conflicts, 0);
        assert_eq!(merged.data, b"ONE\ntwo\nthree\nfour\nFIVE\n");
    }

    #[test]
    fn the_same_lines_changed_twice_conflict() {
        let merged = merge_text(b"a\nb\nc\n", b"a\nB1\nc\n", b"a\nB2\nc\n", "HEAD", "feature");
        assert_eq!(merged.conflicts, 1);
        assert_eq!(String::from_utf8(merged.data).unwrap(), "a\n<<<<<<< HEAD\nB1\n=======\nB2\n>>>>>>> feature\nc\n");
        let same = merge_text(b"a\nb\n", b"a\nX\n", b"a\nX\n", "o", "t");
        assert_eq!((same.conflicts, same.data), (0, b"a\nX\n".to_vec()));
    }
}
