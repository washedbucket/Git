//! Diffs: Myers' algorithm in linear space on lines (with common ends trimmed first and a cost limit so a pathological
//! pair of files cannot take forever), unified patches in git's exact format (headers, modes, `index` lines, hunk
//! headers with the function line, `\ No newline at end of file`), line counts for `--numstat`, and rename detection.

use crate::object::mode;
use crate::oid::Oid;
use std::collections::HashMap;

/// Above this many edit steps the search stops looking for the smallest diff and marks the rest as changed.
const COST_LIMIT: usize = 4096;

/// Which lines of `a` were removed and which of `b` were added.
pub struct Marks {
    pub removed: Vec<bool>,
    pub added: Vec<bool>,
}

/// Splits text into lines, each keeping its `\n`.
pub fn lines(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, b) in data.iter().enumerate() {
        if *b == b'\n' {
            out.push(&data[start..=i]);
            start = i + 1;
        }
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

/// Marks the changed lines between two lists of lines.
pub fn diff_lines(a: &[&[u8]], b: &[&[u8]]) -> Marks {
    // Lines become numbers so comparing them is cheap.
    let mut ids: HashMap<&[u8], u32> = HashMap::with_capacity(a.len() + b.len());
    let mut a_ids = Vec::with_capacity(a.len());
    for line in a {
        let next = ids.len() as u32;
        a_ids.push(*ids.entry(*line).or_insert(next));
    }
    let mut b_ids = Vec::with_capacity(b.len());
    for line in b {
        let next = ids.len() as u32;
        b_ids.push(*ids.entry(*line).or_insert(next));
    }
    diff_ids(&a_ids, &b_ids)
}

pub fn diff_ids(a: &[u32], b: &[u32]) -> Marks {
    let mut marks = Marks { removed: vec![false; a.len()], added: vec![false; b.len()] };
    let mut vf = Vec::new();
    let mut vb = Vec::new();
    split(a, b, 0, a.len(), 0, b.len(), &mut marks, &mut vf, &mut vb);
    marks
}

#[allow(clippy::too_many_arguments)]
fn split(
    a: &[u32],
    b: &[u32],
    mut a_lo: usize,
    mut a_hi: usize,
    mut b_lo: usize,
    mut b_hi: usize,
    marks: &mut Marks,
    vf: &mut Vec<isize>,
    vb: &mut Vec<isize>,
) {
    while a_lo < a_hi && b_lo < b_hi && a[a_lo] == b[b_lo] {
        a_lo += 1;
        b_lo += 1;
    }
    while a_lo < a_hi && b_lo < b_hi && a[a_hi - 1] == b[b_hi - 1] {
        a_hi -= 1;
        b_hi -= 1;
    }
    if a_lo == a_hi {
        marks.added[b_lo..b_hi].fill(true);
        return;
    }
    if b_lo == b_hi {
        marks.removed[a_lo..a_hi].fill(true);
        return;
    }
    match middle(a, b, a_lo, a_hi, b_lo, b_hi, vf, vb) {
        Some((x, y)) if (x, y) != (a_lo, b_lo) && (x, y) != (a_hi, b_hi) => {
            split(a, b, a_lo, x, b_lo, y, marks, vf, vb);
            split(a, b, x, a_hi, y, b_hi, marks, vf, vb);
        }
        _ => {
            marks.removed[a_lo..a_hi].fill(true);
            marks.added[b_lo..b_hi].fill(true);
        }
    }
}

/// A point on a shortest edit path through the middle of the box, found from both ends at once.
#[allow(clippy::too_many_arguments)]
fn middle(
    a: &[u32],
    b: &[u32],
    a_lo: usize,
    a_hi: usize,
    b_lo: usize,
    b_hi: usize,
    vf: &mut Vec<isize>,
    vb: &mut Vec<isize>,
) -> Option<(usize, usize)> {
    let n = (a_hi - a_lo) as isize;
    let m = (b_hi - b_lo) as isize;
    let delta = n - m;
    let odd = delta & 1 != 0;
    let max = ((n + m + 1) / 2) as usize;
    let offset = max as isize + 1;
    let size = 2 * max + 3;
    vf.clear();
    vf.resize(size, 0);
    vb.clear();
    vb.resize(size, 0);
    let at = |k: isize| (k + offset) as usize;
    for d in 0..=max.min(COST_LIMIT) as isize {
        let mut k = -d;
        while k <= d {
            let mut x =
                if k == -d || (k != d && vf[at(k - 1)] < vf[at(k + 1)]) { vf[at(k + 1)] } else { vf[at(k - 1)] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[a_lo + x as usize] == b[b_lo + y as usize] {
                x += 1;
                y += 1;
            }
            vf[at(k)] = x;
            let back = delta - k;
            if odd && back >= -(d - 1) && back < d && x + vb[at(back)] >= n {
                return Some((a_lo + x as usize, b_lo + y as usize));
            }
            k += 2;
        }
        let mut k = -d;
        while k <= d {
            let mut x =
                if k == -d || (k != d && vb[at(k - 1)] < vb[at(k + 1)]) { vb[at(k + 1)] } else { vb[at(k - 1)] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[a_hi - 1 - x as usize] == b[b_hi - 1 - y as usize] {
                x += 1;
                y += 1;
            }
            vb[at(k)] = x;
            let forward = delta - k;
            if !odd && forward >= -d && forward <= d && x + vf[at(forward)] >= n {
                let fx = n - x;
                let fy = fx - forward;
                return Some((a_lo + fx as usize, b_lo + fy as usize));
            }
            k += 2;
        }
    }
    None
}

/// A run of changes: lines `a_start..a_start+a_len` of the old side became `b_start..b_start+b_len` of the new.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    pub a_start: usize,
    pub a_len: usize,
    pub b_start: usize,
    pub b_len: usize,
}

pub fn changes(marks: &Marks) -> Vec<Change> {
    let (n, m) = (marks.removed.len(), marks.added.len());
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < n || j < m {
        // Only unmatched lines on one side are left; they are all changes.
        if i < n && j < m && !marks.removed[i] && !marks.added[j] {
            i += 1;
            j += 1;
            continue;
        }
        let (a_start, b_start) = (i, j);
        while i < n && marks.removed[i] {
            i += 1;
        }
        while j < m && marks.added[j] {
            j += 1;
        }
        if i == a_start && j == b_start {
            if i < n {
                i += 1;
            } else {
                j += 1;
            }
        }
        out.push(Change { a_start, a_len: i - a_start, b_start, b_len: j - b_start });
    }
    out
}

/// Added and removed line counts.
pub fn count(old: &[u8], new: &[u8]) -> (u64, u64) {
    let (a, b) = (lines(old), lines(new));
    let marks = diff_lines(&a, &b);
    (marks.added.iter().filter(|x| **x).count() as u64, marks.removed.iter().filter(|x| **x).count() as u64)
}

/// Git's default function line: the last line before a hunk that starts with a letter, `_` or `$`.
fn function_line(lines: &[&[u8]], before: usize) -> Option<String> {
    lines[..before.min(lines.len())]
        .iter()
        .rev()
        .find(|l| l.first().is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_' || *c == b'$'))
        .map(|l| {
            let text = String::from_utf8_lossy(l);
            let trimmed = text.trim_end();
            let mut cut = trimmed.len().min(80);
            while !trimmed.is_char_boundary(cut) {
                cut -= 1;
            }
            trimmed[..cut].trim_end().to_string()
        })
}

fn range(start: usize, len: usize) -> String {
    match len {
        0 => format!("{},0", start),
        1 => format!("{}", start + 1),
        _ => format!("{},{}", start + 1, len),
    }
}

fn push_line(out: &mut String, sign: char, line: &[u8]) {
    out.push(sign);
    out.push_str(&String::from_utf8_lossy(line));
    if !line.ends_with(b"\n") {
        out.push_str("\n\\ No newline at end of file\n");
    }
}

/// The hunks of a unified diff between two texts with `context` lines around each change.
pub fn hunks(old: &[u8], new: &[u8], context: usize) -> String {
    let (a, b) = (lines(old), lines(new));
    let marks = diff_lines(&a, &b);
    let all = changes(&marks);
    let mut out = String::new();
    let mut i = 0;
    while i < all.len() {
        // Changes closer than twice the context share a hunk.
        let mut j = i;
        while j + 1 < all.len() && all[j + 1].a_start - (all[j].a_start + all[j].a_len) <= 2 * context {
            j += 1;
        }
        let first = all[i];
        let last = all[j];
        let a_start = first.a_start.saturating_sub(context);
        let b_start = first.b_start - (first.a_start - a_start);
        let a_end = (last.a_start + last.a_len + context).min(a.len());
        let b_end = (last.b_start + last.b_len + (a_end - (last.a_start + last.a_len))).min(b.len());
        out.push_str(&format!("@@ -{} +{} @@", range(a_start, a_end - a_start), range(b_start, b_end - b_start)));
        if let Some(function) = function_line(&a, a_start) {
            out.push(' ');
            out.push_str(&function);
        }
        out.push('\n');
        let mut x = a_start;
        for change in &all[i..=j] {
            while x < change.a_start {
                push_line(&mut out, ' ', a[x]);
                x += 1;
            }
            for line in &a[change.a_start..change.a_start + change.a_len] {
                push_line(&mut out, '-', line);
            }
            for line in &b[change.b_start..change.b_start + change.b_len] {
                push_line(&mut out, '+', line);
            }
            x = change.a_start + change.a_len;
        }
        while x < a_end {
            push_line(&mut out, ' ', a[x]);
            x += 1;
        }
        i = j + 1;
    }
    out
}

/// One side of a file in a diff.
#[derive(Debug, Clone)]
pub struct Side {
    pub mode: u32,
    pub oid: Oid,
    pub data: Vec<u8>,
}

/// A changed file: `old` missing means added, `new` missing means deleted.
#[derive(Debug, Clone)]
pub struct FileChange {
    pub path: String,
    pub old_path: Option<String>,
    pub old: Option<Side>,
    pub new: Option<Side>,
    /// For renames: how alike the two sides are, in percent.
    pub similarity: Option<u32>,
}

impl FileChange {
    pub fn is_binary(&self) -> bool {
        self.old.as_ref().is_some_and(|s| !crate::worktree::is_text(&s.data))
            || self.new.as_ref().is_some_and(|s| !crate::worktree::is_text(&s.data))
    }

    pub fn counts(&self) -> Option<(u64, u64)> {
        if self.is_binary() {
            return None;
        }
        let empty = Vec::new();
        Some(count(self.old.as_ref().map_or(&empty, |s| &s.data), self.new.as_ref().map_or(&empty, |s| &s.data)))
    }

    /// The change as a `git diff` patch. `abbrev` gives the length of the names on the `index` line.
    pub fn patch(&self, abbrev: &dyn Fn(&Oid) -> String) -> String {
        self.patch_context(abbrev, 3)
    }

    /// Like `patch`, with `context` lines around each change (`--unified=<n>`).
    pub fn patch_context(&self, abbrev: &dyn Fn(&Oid) -> String, context: usize) -> String {
        let old_name = self.old_path.as_deref().unwrap_or(&self.path);
        let mut out = format!("diff --git a/{old_name} b/{}\n", self.path);
        let zero = "0".repeat(abbrev(&Oid::ZERO).len().max(7));
        let mut same_mode = None;
        match (&self.old, &self.new) {
            (None, Some(new)) => {
                out.push_str(&format!("new file mode {:06o}\n", new.mode));
                out.push_str(&format!("index {zero}..{}\n", abbrev(&new.oid)));
            }
            (Some(old), None) => {
                out.push_str(&format!("deleted file mode {:06o}\n", old.mode));
                out.push_str(&format!("index {}..{zero}\n", abbrev(&old.oid)));
            }
            (Some(old), Some(new)) => {
                if old.mode != new.mode {
                    out.push_str(&format!("old mode {:06o}\nnew mode {:06o}\n", old.mode, new.mode));
                }
                if let Some(similarity) = self.similarity {
                    out.push_str(&format!(
                        "similarity index {similarity}%\nrename from {old_name}\nrename to {}\n",
                        self.path
                    ));
                }
                if old.oid != new.oid {
                    if old.mode == new.mode {
                        same_mode = Some(old.mode);
                    }
                    out.push_str(&format!("index {}..{}", abbrev(&old.oid), abbrev(&new.oid)));
                    if let Some(mode) = same_mode {
                        out.push_str(&format!(" {mode:06o}"));
                    }
                    out.push('\n');
                }
            }
            (None, None) => return String::new(),
        }
        let old_data = self.old.as_ref().map(|s| s.data.as_slice()).unwrap_or_default();
        let new_data = self.new.as_ref().map(|s| s.data.as_slice()).unwrap_or_default();
        if self.old.as_ref().map(|s| s.oid) == self.new.as_ref().map(|s| s.oid) {
            return out;
        }
        let a_label = if self.old.is_some() { format!("a/{old_name}") } else { "/dev/null".into() };
        let b_label = if self.new.is_some() { format!("b/{}", self.path) } else { "/dev/null".into() };
        if self.is_binary() {
            out.push_str(&format!("Binary files {a_label} and {b_label} differ\n"));
            return out;
        }
        if old_data.is_empty() && new_data.is_empty() {
            return out;
        }
        out.push_str(&format!("--- {a_label}\n+++ {b_label}\n"));
        out.push_str(&hunks(old_data, new_data, context));
        out
    }
}

/// The number of lines two texts share, as a share of the larger, in percent (for rename detection).
pub fn similarity(a: &[u8], b: &[u8]) -> u32 {
    if a == b {
        return 100;
    }
    let (la, lb) = (lines(a), lines(b));
    let total = la.len().max(lb.len());
    if total == 0 {
        return 100;
    }
    let mut counts: HashMap<&[u8], i64> = HashMap::new();
    for l in &la {
        *counts.entry(l).or_default() += 1;
    }
    let mut common = 0;
    for l in &lb {
        if let Some(c) = counts.get_mut(l)
            && *c > 0
        {
            *c -= 1;
            common += 1;
        }
    }
    (common * 100 / total) as u32
}

/// Pairs deleted and added files that are the same file moved (identical, or at least `threshold` percent alike).
pub fn detect_renames(changes: &mut Vec<FileChange>, threshold: u32) {
    let deleted: Vec<usize> = (0..changes.len()).filter(|i| changes[*i].new.is_none()).collect();
    let added: Vec<usize> = (0..changes.len()).filter(|i| changes[*i].old.is_none()).collect();
    if deleted.is_empty() || added.is_empty() {
        return;
    }
    let mut pairs: Vec<(usize, usize, u32)> = Vec::new();
    let mut used_old = vec![false; changes.len()];
    let mut used_new = vec![false; changes.len()];
    // Identical content first: cheap and certain.
    for &d in &deleted {
        let old = changes[d].old.as_ref().map(|s| s.oid);
        if let Some(&a) = added.iter().find(|a| !used_new[**a] && changes[**a].new.as_ref().map(|s| s.oid) == old) {
            used_old[d] = true;
            used_new[a] = true;
            pairs.push((d, a, 100));
        }
    }
    // Then similar content, for a bounded number of candidates.
    if deleted.len() * added.len() <= 400 * 400 {
        let mut scored = Vec::new();
        for &d in deleted.iter().filter(|d| !used_old[**d]) {
            for &a in added.iter().filter(|a| !used_new[**a]) {
                let (Some(old), Some(new)) = (&changes[d].old, &changes[a].new) else { continue };
                if mode::is_blob(old.mode)
                    && mode::is_blob(new.mode)
                    && crate::worktree::is_text(&old.data)
                    && crate::worktree::is_text(&new.data)
                {
                    let (x, y) = (old.data.len().max(1), new.data.len().max(1));
                    // Sizes far apart cannot reach the threshold.
                    if x.min(y) * 100 / x.max(y) < threshold as usize {
                        continue;
                    }
                    let score = similarity(&old.data, &new.data);
                    if score >= threshold {
                        scored.push((score, d, a));
                    }
                }
            }
        }
        scored.sort_by_key(|x| std::cmp::Reverse(x.0));
        for (score, d, a) in scored {
            if !used_old[d] && !used_new[a] {
                used_old[d] = true;
                used_new[a] = true;
                pairs.push((d, a, score));
            }
        }
    }
    let mut remove = Vec::new();
    for (d, a, score) in pairs {
        let old_path = changes[d].path.clone();
        changes[a].old = changes[d].old.take();
        changes[a].old_path = Some(old_path);
        changes[a].similarity = Some(score);
        remove.push(d);
    }
    remove.sort_unstable();
    for d in remove.into_iter().rev() {
        changes.remove(d);
    }
    changes.sort_by(|x, y| x.path.cmp(&y.path));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(old: &[u8], new: &[u8]) -> Vec<u8> {
        // Rebuild `new` from `old` and the marks, to prove the marks describe a real edit.
        let (a, b) = (lines(old), lines(new));
        let marks = diff_lines(&a, &b);
        let kept_a: Vec<&[u8]> = a.iter().zip(&marks.removed).filter(|(_, r)| !**r).map(|(l, _)| *l).collect();
        let kept_b: Vec<&[u8]> = b.iter().zip(&marks.added).filter(|(_, r)| !**r).map(|(l, _)| *l).collect();
        assert_eq!(kept_a, kept_b, "the unchanged lines must be the same on both sides");
        new.to_vec()
    }

    #[test]
    fn small_edits_are_found_exactly() {
        let old = b"a\nb\nc\nd\ne\nf\n";
        let new = b"a\nB\nc\nd\nf\ng\n";
        apply(old, new);
        let (added, removed) = count(old, new);
        assert_eq!((added, removed), (2, 2));
        let patch = hunks(old, new, 3);
        assert_eq!(patch, "@@ -1,6 +1,6 @@\n a\n-b\n+B\n c\n d\n-e\n f\n+g\n");
    }

    #[test]
    fn missing_final_newlines_are_marked() {
        let patch = hunks(b"one\ntwo", b"one\nthree\n", 3);
        assert_eq!(patch, "@@ -1,2 +1,2 @@\n one\n-two\n\\ No newline at end of file\n+three\n");
    }

    #[test]
    fn random_edits_always_reconstruct() {
        let mut seed = 7u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..200 {
            let a: Vec<u32> = (0..(next() % 60)).map(|_| (next() % 6) as u32).collect();
            let b: Vec<u32> = (0..(next() % 60)).map(|_| (next() % 6) as u32).collect();
            let marks = diff_ids(&a, &b);
            let ka: Vec<u32> = a.iter().zip(&marks.removed).filter(|(_, r)| !**r).map(|(x, _)| *x).collect();
            let kb: Vec<u32> = b.iter().zip(&marks.added).filter(|(_, r)| !**r).map(|(x, _)| *x).collect();
            assert_eq!(ka, kb);
        }
    }
}
