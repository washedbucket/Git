//! The commands an editor leans on beyond the everyday ones: blame, log with formats, show of commits and blobs,
//! for-each-ref, check-ignore, and the stash forms that list and show. Each handles the argument forms editors send
//! and refuses the rest with an error.

use super::{Quiet, abbrev, cwd, open, outln, outp, stdin, take_flag, take_paths, take_value};
use crate::status::{self, Target};
use crate::{Oid, Repository, diff, ops, revparse, revwalk};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashMap};

pub fn run(command: &str, args: Vec<String>) -> Result<()> {
    match command {
        "blame" => blame(args),
        "for-each-ref" => for_each_ref(args),
        "check-ignore" => check_ignore(args),
        other => bail!("'{other}' is not a gitx command; see gitx --help"),
    }
}

/// A revision as git spells it plus `stash@{n}`, which names the n-th entry of the stash's reflog.
pub(super) fn resolve(repo: &Repository, spec: &str) -> Result<Oid> {
    if let Some(rest) = spec.strip_prefix("stash@{") {
        let (index, suffix) = rest.split_once('}').context("a stash@{n} name is not closed")?;
        let index: usize = index.parse().context("stash@{n} wants a number")?;
        let entry = repo.refs.reflog_full("refs/stash").into_iter().nth(index).context("there is no such stash")?;
        return if suffix.is_empty() { Ok(entry.1) } else { revparse::resolve(repo, &format!("{}{suffix}", entry.1)) };
    }
    revparse::resolve(repo, spec)
}

/// A format with git's `%` placeholders filled from a commit.
fn format_commit(
    template: &str,
    repo: &Repository,
    oid: &Oid,
    commit: &crate::Commit,
    names: &HashMap<Oid, Vec<String>>,
) -> String {
    let mut out = String::new();
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '%' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let rest: String = chars[i + 1..].iter().take(2).collect();
        let (text, used) = match rest.as_str() {
            r if r.starts_with('H') => (oid.to_string(), 1),
            r if r.starts_with('h') => (repo.odb.shortest(oid, 7), 1),
            r if r.starts_with('P') => (commit.parents.iter().map(Oid::to_string).collect::<Vec<_>>().join(" "), 1),
            r if r.starts_with('p') => (commit.parents.iter().map(|p| p.short(7)).collect::<Vec<_>>().join(" "), 1),
            "an" => (commit.author.name.clone(), 2),
            "ae" => (commit.author.email.clone(), 2),
            "at" => (commit.author.time.to_string(), 2),
            "cn" => (commit.committer.name.clone(), 2),
            "ce" => (commit.committer.email.clone(), 2),
            "ct" => (commit.committer.time.to_string(), 2),
            "aI" => (commit.author.iso(), 2),
            r if r.starts_with('s') => (
                commit.message.trim_start().split("\n\n").next().unwrap_or("").lines().collect::<Vec<_>>().join(" "),
                1,
            ),
            r if r.starts_with('b') => {
                let mut lines = commit.message.trim_end().lines();
                let _ = lines.by_ref().take_while(|l| !l.trim().is_empty()).count();
                (lines.collect::<Vec<_>>().join("\n"), 1)
            }
            r if r.starts_with('D') => (names.get(oid).map(|n| n.join(", ")).unwrap_or_default(), 1),
            r if r.starts_with('n') => ("\n".into(), 1),
            r if r.starts_with('%') => ("%".into(), 1),
            r if r.starts_with('x') => {
                let hex: String = chars[i + 2..].iter().take(2).collect();
                match u8::from_str_radix(&hex, 16) {
                    Ok(b) => ((b as char).to_string(), 3),
                    Err(_) => ("%x".into(), 1),
                }
            }
            _ => ("%".into(), 0),
        };
        out.push_str(&text);
        i += 1 + used;
    }
    out
}

/// What names a commit in `log --decorate`, in git's order: `HEAD -> branch` first, then tags, remote branches and
/// local branches, each group last name first.
fn decorations(repo: &Repository) -> HashMap<Oid, Vec<String>> {
    let mut map: HashMap<Oid, Vec<String>> = HashMap::new();
    let current = repo.branch().ok().flatten();
    let head = repo.head().ok().flatten();
    let mut group = |prefix: &str, label: &dyn Fn(&str) -> Option<String>| {
        let mut found: Vec<(Oid, String)> = Vec::new();
        for (name, oid) in repo.refs.list(prefix).unwrap_or_default() {
            let oid = repo.peel(&oid).map(|(_, o)| o).unwrap_or(oid);
            if let Some(text) = label(&name) {
                found.push((oid, text));
            }
        }
        for (oid, text) in found.into_iter().rev() {
            map.entry(oid).or_default().push(text);
        }
    };
    group("refs/tags/", &|n| Some(format!("tag: {}", n.trim_start_matches("refs/tags/"))));
    group("refs/remotes/", &|n| Some(n.trim_start_matches("refs/remotes/").to_string()));
    let cur = current.clone();
    group("refs/heads/", &|n| {
        let short = n.trim_start_matches("refs/heads/");
        (cur.as_deref() != Some(short)).then(|| short.to_string())
    });
    if let Some(head) = head {
        let label = match &current {
            Some(b) => format!("HEAD -> {b}"),
            None => "HEAD".to_string(),
        };
        map.entry(head).or_default().insert(0, label);
    }
    map
}

fn change_letter(c: &diff::FileChange) -> String {
    match (&c.old, &c.new) {
        (None, Some(_)) => "A".into(),
        (Some(_), None) => "D".into(),
        _ if c.old_path.is_some() => format!("R{:03}", c.similarity.unwrap_or(100)),
        _ => "M".into(),
    }
}

/// `name-status` lines of a change list.
pub(super) fn name_status(changes: &[diff::FileChange], names_only: bool, nul: bool) -> String {
    let mut out = String::new();
    let end = if nul { '\0' } else { '\n' };
    let tab = if nul { '\0' } else { '\t' };
    for c in changes {
        if names_only {
            out.push_str(&c.path);
        } else {
            out.push_str(&change_letter(c));
            out.push(tab);
            if let Some(old) = &c.old_path {
                out.push_str(old);
                out.push(tab);
            }
            out.push_str(&c.path);
        }
        out.push(end);
    }
    out
}

/// `git diff --stat`: a line per file with its counts and a bar scaled to 80 columns, then the totals.
pub(super) fn stat_text(changes: &[diff::FileChange]) -> String {
    struct Row {
        name: String,
        add: usize,
        del: usize,
        bin: Option<(usize, usize)>,
    }
    fn shown(c: &diff::FileChange) -> String {
        let Some(old) = &c.old_path else { return c.path.clone() };
        let (a, b): (Vec<char>, Vec<char>) = (old.chars().collect(), c.path.chars().collect());
        let mut prefix = 0;
        for (i, (x, y)) in a.iter().zip(&b).enumerate() {
            if x != y {
                break;
            }
            if *x == '/' {
                prefix = i + 1;
            }
        }
        let mut suffix = 0;
        for i in 1..=a.len().min(b.len()).saturating_sub(prefix) {
            let (x, y) = (a[a.len() - i], b[b.len() - i]);
            if x != y {
                break;
            }
            if x == '/' {
                suffix = i;
            }
        }
        let head: String = a[..prefix].iter().collect();
        let tail: String = a[a.len() - suffix..].iter().collect();
        let from: String = a[prefix..a.len() - suffix].iter().collect();
        let to: String = b[prefix..b.len() - suffix].iter().collect();
        if prefix == 0 && suffix == 0 {
            format!("{old} => {}", c.path)
        } else {
            format!("{head}{{{from} => {to}}}{tail}")
        }
    }
    let rows: Vec<Row> = changes
        .iter()
        .map(|c| match c.counts() {
            Some((a, d)) => Row { name: shown(c), add: a as usize, del: d as usize, bin: None },
            None => Row {
                name: shown(c),
                add: 0,
                del: 0,
                bin: Some((c.old.as_ref().map_or(0, |s| s.data.len()), c.new.as_ref().map_or(0, |s| s.data.len()))),
            },
        })
        .collect();
    if rows.is_empty() {
        return String::new();
    }
    let max_change = rows.iter().map(|r| r.add + r.del).max().unwrap_or(0);
    let mut number_width = max_change.to_string().len();
    if rows.iter().any(|r| r.bin.is_some()) {
        number_width = number_width.max(3);
    }
    let mut name_width = rows.iter().map(|r| r.name.chars().count()).max().unwrap_or(0);
    let width = 80usize;
    let mut graph_width = max_change;
    if name_width + number_width + 6 + graph_width > width {
        if graph_width > (width * 3 / 8).saturating_sub(number_width + 6) {
            graph_width = (width * 3 / 8).saturating_sub(number_width + 6).max(6);
        }
        if name_width > width - number_width - 6 - graph_width {
            name_width = width - number_width - 6 - graph_width;
        } else {
            graph_width = width - number_width - 6 - name_width;
        }
    }
    let scale = |n: usize| if n == 0 { 0 } else { 1 + n * (graph_width - 1) / max_change.max(1) };
    let mut out = String::new();
    let (mut insertions, mut deletions) = (0, 0);
    for r in &rows {
        let mut name = r.name.clone();
        if name.chars().count() > name_width {
            let keep = name_width.saturating_sub(3);
            let tail: String = name.chars().rev().take(keep).collect::<Vec<_>>().into_iter().rev().collect();
            name = match tail.find('/') {
                Some(i) => format!("...{}", &tail[i..]),
                None => format!("...{tail}"),
            };
        }
        let pad = name_width.saturating_sub(name.chars().count());
        out.push_str(&format!(" {name}{} |", " ".repeat(pad)));
        if let Some((old, new)) = r.bin {
            out.push_str(&format!(" Bin {old} -> {new} bytes\n"));
            continue;
        }
        insertions += r.add;
        deletions += r.del;
        let (mut add, mut del) = (r.add, r.del);
        if graph_width <= max_change {
            let mut total = scale(add + del);
            if total < 2 && add > 0 && del > 0 {
                total = 2;
            }
            if add < del {
                add = scale(add);
                del = total - add;
            } else {
                del = scale(del);
                add = total - del;
            }
        }
        let bar = format!("{}{}", "+".repeat(add), "-".repeat(del));
        out.push_str(&format!(" {:>number_width$}{}{bar}\n", r.add + r.del, if bar.is_empty() { "" } else { " " }));
    }
    let files = rows.len();
    out.push_str(&format!(" {files} file{} changed", if files == 1 { "" } else { "s" }));
    if insertions > 0 || deletions == 0 {
        out.push_str(&format!(", {insertions} insertion{}(+)", if insertions == 1 { "" } else { "s" }));
    }
    if deletions > 0 || insertions == 0 {
        out.push_str(&format!(", {deletions} deletion{}(-)", if deletions == 1 { "" } else { "s" }));
    }
    out.push('\n');
    out
}

fn changes_of(repo: &Repository, commit: &crate::Commit, paths: &[Vec<u8>]) -> Result<Vec<diff::FileChange>> {
    let parent = commit.parents.first().map(|p| repo.commit(p).map(|c| c.tree)).transpose()?;
    status::changes(repo, Target::Trees(parent, Some(commit.tree)), paths, true)
}

/// `log` in its editor forms: `--format=`, `-n`, `--skip`, `--grep` with `-i --fixed-strings`, `--all`, a revision,
/// `--name-status` and a path (`--follow` is accepted; a rename ends the history of the old name).
pub(super) fn log(mut args: Vec<String>) -> Result<()> {
    let paths = take_paths(&mut args);
    let template =
        take_value(&mut args, &["--format", "--pretty"])?.map(|t| t.strip_prefix("format:").unwrap_or(&t).to_string());
    let skip: usize = take_value(&mut args, &["--skip"])?.map(|s| s.parse()).transpose()?.unwrap_or(0);
    let grep = take_value(&mut args, &["--grep"])?;
    let mut count = usize::MAX;
    if let Some(i) =
        args.iter().position(|a| a.starts_with("-n") && a.len() > 2 && a[2..].chars().all(|c| c.is_ascii_digit()))
    {
        count = args.remove(i)[2..].parse()?;
    } else if let Some(n) = take_value(&mut args, &["-n", "--max-count"])? {
        count = n.parse()?;
    }
    if let Some(i) =
        args.iter().position(|a| a.len() > 1 && a.starts_with('-') && a[1..].chars().all(|c| c.is_ascii_digit()))
    {
        count = args.remove(i)[1..].parse()?;
    }
    let decorate = take_flag(&mut args, &["--decorate", "--decorate=short", "--decorate=full", "--decorate=auto"]);
    take_flag(
        &mut args,
        &[
            "--no-decorate",
            "--no-color",
            "--color=never",
            "--abbrev-commit",
            "--no-abbrev-commit",
            "--topo-order",
            "--date-order",
        ],
    );
    let graph = take_flag(&mut args, &["--graph"]);
    let all = take_flag(&mut args, &["--all"]);
    let name_status_flag = take_flag(&mut args, &["--name-status"]);
    let follow = take_flag(&mut args, &["--follow"]);
    take_flag(&mut args, &["-i", "--fixed-strings", "-F", "--no-merges"]);
    let oneline = take_flag(&mut args, &["--oneline"]);
    let repo = open()?;
    let (from, hide) = if all {
        let mut tips: Vec<Oid> = Vec::new();
        for prefix in ["refs/heads/", "refs/remotes/", "refs/tags/"] {
            for (_, oid) in repo.refs.list(prefix)? {
                tips.push(repo.peel(&oid).map(|(_, o)| o).unwrap_or(oid));
            }
        }
        if let Some(head) = repo.head()? {
            tips.push(head);
        }
        tips.sort();
        tips.dedup();
        (tips, Vec::new())
    } else {
        revparse::range(&repo, args.first().map(String::as_str).unwrap_or("HEAD"))?
    };
    let path = paths.first().map(|p| ops::clean_path(p)).transpose()?;
    let wanted = if grep.is_some() { usize::MAX } else { count.saturating_add(skip) };
    let names = decorations(&repo);
    let needle = grep.as_ref().map(|g| g.to_lowercase());
    let mut shown = 0;
    let mut seen = 0;
    let following = follow && path.is_some();
    let mut walked = revwalk::log(
        &repo,
        &from,
        &hide,
        if following { None } else { path.as_deref() },
        if graph || following { usize::MAX } else { wanted },
    )?;
    let mut renames: std::collections::HashMap<Oid, Vec<diff::FileChange>> = std::collections::HashMap::new();
    if following {
        let mut current = String::from_utf8_lossy(path.as_deref().unwrap_or_default()).into_owned();
        let mut kept = Vec::new();
        for (oid, commit) in walked {
            let hit = changes_of(&repo, &commit, &[])?.into_iter().find(|c| c.path == current);
            if let Some(change) = hit {
                if let Some(old) = &change.old_path {
                    current = old.clone();
                }
                renames.insert(oid, vec![change]);
                kept.push((oid, commit));
            }
        }
        walked = kept;
    }
    if graph {
        walked = topo_order(walked);
    }
    let mut lanes = Graph::default();
    for (oid, commit) in walked {
        if let Some(n) = &needle
            && !commit.message.to_lowercase().contains(n)
        {
            continue;
        }
        seen += 1;
        if seen <= skip {
            continue;
        }
        if shown >= count {
            break;
        }
        shown += 1;
        let tags = match names.get(&oid) {
            Some(n) if decorate => format!(" ({})", n.join(", ")),
            _ => String::new(),
        };
        let line = match (&template, oneline) {
            (Some(t), _) => format_commit(t, &repo, &oid, &commit, &names),
            (None, true) => format!("{}{tags} {}", repo.odb.shortest(&oid, 7), commit.subject()),
            (None, false) => format!(
                "commit {oid}{tags}\nAuthor: {} <{}>\nDate:   {}\n\n    {}",
                commit.author.name,
                commit.author.email,
                commit.author.iso(),
                commit.subject()
            ),
        };
        if graph {
            let (first, rest, after) = lanes.step(oid, &commit.parents);
            for (i, l) in line.lines().enumerate() {
                outln!("{}{l}", if i == 0 { &first } else { &rest });
            }
            for l in after {
                outln!("{l}");
            }
        } else {
            outln!("{line}");
        }
        if name_status_flag {
            let changes = match renames.remove(&oid) {
                Some(found) => found,
                None => changes_of(&repo, &commit, path.as_ref().map(std::slice::from_ref).unwrap_or(&[]))?,
            };
            outln!();
            outp!("{}", name_status(&changes, false, false));
        }
    }
    Ok(())
}

/// Commits as `--graph` shows them (`--topo-order`): no commit before all its children, and a branch is followed to
/// its end before the next one starts.
fn topo_order(listed: Vec<(Oid, crate::Commit)>) -> Vec<(Oid, crate::Commit)> {
    let index: HashMap<Oid, usize> = listed.iter().enumerate().map(|(i, (o, _))| (*o, i)).collect();
    let mut children = vec![0usize; listed.len()];
    for (_, c) in &listed {
        for p in &c.parents {
            if let Some(&i) = index.get(p) {
                children[i] += 1;
            }
        }
    }
    let mut stack: Vec<usize> = (0..listed.len()).filter(|&i| children[i] == 0).collect();
    stack.reverse();
    let mut order = Vec::with_capacity(listed.len());
    while let Some(i) = stack.pop() {
        order.push(i);
        for p in &listed[i].1.parents {
            if let Some(&j) = index.get(p) {
                children[j] -= 1;
                if children[j] == 0 {
                    stack.push(j);
                }
            }
        }
    }
    let mut slots: Vec<Option<(Oid, crate::Commit)>> = listed.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| slots[i].take()).collect()
}

/// The lanes of `log --graph`: which commit each column waits for.
#[derive(Default)]
struct Graph {
    lanes: Vec<Oid>,
}

impl Graph {
    fn pad(mut text: String, lanes: usize) -> String {
        while text.chars().count() < lanes * 2 {
            text.push(' ');
        }
        text
    }

    /// The drawing of one commit: its row, the prefix of the rest of its lines, and the connector lines that follow.
    fn step(&mut self, oid: Oid, parents: &[Oid]) -> (String, String, Vec<String>) {
        let at = match self.lanes.iter().position(|l| *l == oid) {
            Some(i) => i,
            None => {
                self.lanes.push(oid);
                self.lanes.len() - 1
            }
        };
        let old = self.lanes.clone();
        let mut next: Vec<Oid> = Vec::new();
        let mut dest: Vec<Option<usize>> = Vec::new();
        for (i, lane) in old.iter().enumerate() {
            if i == at {
                for p in parents {
                    if !next.contains(p) {
                        next.push(*p);
                    }
                }
                dest.push(parents.first().and_then(|p| next.iter().position(|n| n == p)));
            } else {
                let pos = match next.iter().position(|n| n == lane) {
                    Some(p) => p,
                    None => {
                        next.push(*lane);
                        next.len() - 1
                    }
                };
                dest.push(Some(pos));
            }
        }
        let extra = if parents.len() > 1 {
            next.len().saturating_sub(old.len() - usize::from(dest[at].is_none())).min(parents.len() - 1)
        } else {
            0
        };
        let width = old.len().max(next.len());
        let mut row = String::new();
        for i in 0..old.len() {
            row.push_str(if i == at { "* " } else { "| " });
        }
        let row = Self::pad(row, width);
        let rest = Self::pad(old.iter().map(|_| "| ").collect(), width);
        let mut after = Vec::new();
        if parents.len() > 1 {
            let mut line = String::new();
            for i in 0..old.len() {
                if i == at {
                    line.push('|');
                    line.push_str(&"\\".repeat(extra.max(1)));
                } else if i > at {
                    while line.chars().count() < 2 * i {
                        line.push(' ');
                    }
                    line.push_str(" \\");
                } else {
                    line.push_str("| ");
                }
            }
            after.push(Self::pad(line, next.len()));
        } else if dest.iter().enumerate().any(|(i, d)| matches!(d, Some(x) if *x != i)) {
            let mut line = vec![' '; old.len() * 2];
            for (i, d) in dest.iter().enumerate() {
                match d {
                    Some(d) if *d == i => line[2 * i] = '|',
                    Some(d) if *d < i => line[2 * i - 1] = '/',
                    Some(_) => line[2 * i + 1] = '\\',
                    None => {}
                }
            }
            after.push(Self::pad(line.into_iter().collect(), old.len()));
        }
        self.lanes = next;
        (row, rest, after)
    }
}

/// The blob named by `rev:path`, `:n:path` or `:path`.
fn blob_at(repo: &Repository, spec: &str) -> Result<Vec<u8>> {
    if let Some(rest) = spec.strip_prefix(':') {
        let (stage, path) = match rest.split_once(':') {
            Some((n, p)) if n.len() == 1 && n.chars().all(|c| c.is_ascii_digit()) => (n.parse::<u8>()?, p),
            _ => (0, rest),
        };
        let entry = repo
            .index()?
            .entries
            .into_iter()
            .find(|e| e.path_str() == path && e.stage() == stage)
            .with_context(|| format!("path '{path}' is not in the index at stage {stage}"))?;
        return repo.odb.read_kind(&entry.oid, crate::Kind::Blob);
    }
    let (rev, path) = spec.split_once(':').context("not a rev:path")?;
    let tree = repo.tree_of(&resolve(repo, rev)?)?;
    let (_, oid) = repo
        .entry_at(&tree, ops::clean_path(path)?.as_slice())?
        .with_context(|| format!("path '{path}' does not exist in '{rev}'"))?;
    repo.odb.read_kind(&oid, crate::Kind::Blob)
}

/// `show` in its editor forms: a blob (`rev:path`), or a commit with `--format=`, `--patch`, `--name-status`,
/// `--name-only`, `--root` and a path.
pub(super) fn show(mut args: Vec<String>) -> Result<()> {
    let paths: Vec<Vec<u8>> = take_paths(&mut args).iter().map(|p| ops::clean_path(p)).collect::<Result<_>>()?;
    let template = take_value(&mut args, &["--format", "--pretty"])?;
    let status_flag = take_flag(&mut args, &["--name-status"]);
    let only = take_flag(&mut args, &["--name-only"]);
    take_flag(&mut args, &["--patch", "-p", "-M", "--root", "--no-color", "--stat"]);
    let repo = open()?;
    let spec = args.first().map(String::as_str).unwrap_or("HEAD");
    if template.is_none() && !status_flag && !only && (spec.contains(':')) {
        super::emit(&blob_at(&repo, spec)?);
        return Ok(());
    }
    let oid = resolve(&repo, spec)?;
    let commit = repo.commit(&revparse::commit(&repo, &oid.to_string())?)?;
    let oid = revparse::commit(&repo, &oid.to_string())?;
    if let Some(t) = template.as_ref().filter(|t| !t.is_empty()) {
        let names = decorations(&repo);
        outln!("{}", format_commit(t.strip_prefix("format:").unwrap_or(t), &repo, &oid, &commit, &names));
    }
    let changes = changes_of(&repo, &commit, &paths)?;
    if status_flag || only {
        outp!("{}", name_status(&changes, only, false));
    } else {
        let short = abbrev(&repo);
        for change in &changes {
            outp!("{}", change.patch(&short));
        }
    }
    Ok(())
}

/// `for-each-ref [--sort=[-]committerdate] [--format=...] <prefix>...` with the fields editors use.
fn for_each_ref(mut args: Vec<String>) -> Result<()> {
    let sort = take_value(&mut args, &["--sort"])?;
    let format = take_value(&mut args, &["--format"])?.unwrap_or_else(|| "%(objectname) %(refname)".into());
    let repo = open()?;
    let current = repo.branch()?;
    let mut rows: Vec<(String, Oid, crate::Commit)> = Vec::new();
    let prefixes: Vec<String> = if args.is_empty() {
        vec!["refs/".into()]
    } else {
        args.iter().map(|p| format!("{}/", p.trim_end_matches('/'))).collect()
    };
    for prefix in &prefixes {
        for (name, oid) in repo.refs.list(prefix)? {
            let tip = repo.peel(&oid).map(|(_, o)| o).unwrap_or(oid);
            if let Ok(commit) = repo.commit(&tip) {
                rows.push((name, tip, commit));
            }
        }
    }
    match sort.as_deref() {
        Some("-committerdate") => rows.sort_by(|a, b| b.2.committer.time.cmp(&a.2.committer.time)),
        Some("committerdate") => rows.sort_by_key(|r| r.2.committer.time),
        _ => rows.sort_by(|a, b| a.0.cmp(&b.0)),
    }
    for (name, oid, commit) in rows {
        let local = name.strip_prefix("refs/heads/");
        let upstream = local.and_then(|b| repo.upstream(b));
        let track = match upstream.as_ref().map(|u| repo.refs.resolve(u)) {
            Some(Ok(Some(up))) => {
                let (ahead, behind) = revwalk::ahead_behind(&repo, oid, up).unwrap_or((0, 0));
                match (ahead, behind) {
                    (0, 0) => String::new(),
                    (a, 0) => format!("[ahead {a}]"),
                    (0, b) => format!("[behind {b}]"),
                    (a, b) => format!("[ahead {a}, behind {b}]"),
                }
            }
            Some(_) => "[gone]".into(),
            None => String::new(),
        };
        let mut line = String::new();
        let chars: Vec<char> = format.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '%' && chars.get(i + 1) == Some(&'(') {
                let end = chars[i..].iter().position(|c| *c == ')').map_or(chars.len(), |p| i + p);
                let field: String = chars[i + 2..end].iter().collect();
                line.push_str(&match field.as_str() {
                    "refname" => name.clone(),
                    "refname:short" => name.split('/').skip(2).collect::<Vec<_>>().join("/"),
                    "HEAD" => {
                        if local.is_some() && local == current.as_deref() {
                            "*".into()
                        } else {
                            " ".into()
                        }
                    }
                    "upstream:short" => upstream
                        .as_deref()
                        .map(|u| u.trim_start_matches("refs/remotes/").to_string())
                        .unwrap_or_default(),
                    "upstream:track" => track.clone(),
                    "objectname" => oid.to_string(),
                    "objectname:short" => repo.odb.shortest(&oid, 7),
                    "contents:subject" | "subject" => commit.subject().to_string(),
                    "committerdate:unix" => commit.committer.time.to_string(),
                    "authorname" => commit.author.name.clone(),
                    other => bail!("the field %({other}) is not supported"),
                });
                i = end + 1;
            } else if chars[i] == '%'
                && chars.get(i + 1).is_some_and(|c| c.is_ascii_hexdigit())
                && chars.get(i + 2).is_some_and(|c| c.is_ascii_hexdigit())
            {
                let hex: String = chars[i + 1..i + 3].iter().collect();
                line.push(u8::from_str_radix(&hex, 16)? as char);
                i += 3;
            } else {
                line.push(chars[i]);
                i += 1;
            }
        }
        outln!("{line}");
    }
    Ok(())
}

/// `check-ignore [-q] <path>...`: exits 0 when something is ignored, 1 when nothing is; a file inside an ignored
/// folder counts.
fn check_ignore(mut args: Vec<String>) -> Result<()> {
    let quiet = take_flag(&mut args, &["-q", "--quiet"]);
    take_flag(&mut args, &["--no-index"]);
    let repo = open()?;
    let rules = repo.ignore();
    let root = repo.workdir()?.to_path_buf();
    let mut any = false;
    for arg in &args {
        let abs = super::at(arg);
        let rel =
            abs.strip_prefix(&root).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_else(|_| arg.clone());
        let mut ignored = false;
        let mut rules = rules.clone();
        rules.add_folder(&root, b"");
        let mut so_far = String::new();
        let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
        for (i, part) in parts.iter().enumerate() {
            if !so_far.is_empty() {
                so_far.push('/');
            }
            so_far.push_str(part);
            let is_dir = i + 1 < parts.len() || abs.is_dir();
            if i + 1 < parts.len() {
                rules.add_folder(&root, format!("{so_far}").as_bytes());
            }
            if rules.is_ignored(so_far.as_bytes(), is_dir) {
                ignored = true;
                break;
            }
        }
        if ignored {
            any = true;
            if !quiet {
                outln!("{arg}");
            }
        }
    }
    if any { Ok(()) } else { Err(Quiet.into()) }
}

/// `blame --porcelain [--contents -] -- <path>`: who last changed each line, in git's porcelain format.
fn blame(mut args: Vec<String>) -> Result<()> {
    let paths = take_paths(&mut args);
    take_flag(&mut args, &["--porcelain", "--line-porcelain", "-p"]);
    let contents = take_value(&mut args, &["--contents"])?;
    let rev = args.first().cloned();
    let path = paths.first().context("name a file")?.clone();
    let bytes_path = ops::clean_path(&path)?;
    let repo = open()?;
    let start = match &rev {
        Some(r) => revparse::commit(&repo, r)?,
        None => repo.head()?.context("there are no commits yet")?,
    };
    let at_commit = |oid: &Oid, file: &[u8]| -> Result<Option<Vec<u8>>> {
        let tree = repo.commit(oid)?.tree;
        match repo.entry_at(&tree, file)? {
            Some((_, blob)) => Ok(Some(repo.odb.read_kind(&blob, crate::Kind::Blob)?)),
            None => Ok(None),
        }
    };
    let base = at_commit(&start, &bytes_path)?.with_context(|| format!("no such path {path} in the revision"))?;
    let (final_text, uncommitted): (Vec<u8>, bool) = match contents.as_deref() {
        Some("-") => (stdin(), true),
        Some(file) => (std::fs::read(super::at(file))?, true),
        None if rev.is_none() => match std::fs::read(super::at(&path)) {
            Ok(work) => (work, true),
            Err(_) => (base.clone(), false),
        },
        None => (base.clone(), false),
    };
    let final_lines = diff::lines(&final_text);
    // Each final line: the commit that gave it and its line number there.
    let mut owner: Vec<Option<(Oid, usize)>> = vec![None; final_lines.len()];
    let mut todo: Vec<(usize, usize)> = (0..final_lines.len()).map(|i| (i, i)).collect();
    if uncommitted {
        let base_lines = diff::lines(&base);
        let marks = diff::diff_lines(&base_lines, &final_lines);
        let kept_old: Vec<usize> = (0..base_lines.len()).filter(|i| !marks.removed[*i]).collect();
        let kept_new: Vec<usize> = (0..final_lines.len()).filter(|i| !marks.added[*i]).collect();
        let map: HashMap<usize, usize> = kept_new.into_iter().zip(kept_old).collect();
        todo = Vec::new();
        for i in 0..final_lines.len() {
            match map.get(&i) {
                Some(old) => todo.push((i, *old)),
                None => owner[i] = Some((Oid::ZERO, i)),
            }
        }
    }
    let mut work: Vec<(Oid, Vec<(usize, usize)>, Vec<u8>)> = vec![(start, todo, bytes_path.clone())];
    let mut file_of: HashMap<Oid, String> = HashMap::new();
    while let Some((commit_oid, mut lines, current)) = work.pop() {
        if lines.is_empty() {
            continue;
        }
        let commit = repo.commit(&commit_oid)?;
        let here = at_commit(&commit_oid, &current)?.unwrap_or_default();
        for parent in &commit.parents {
            if lines.is_empty() {
                break;
            }
            let mut parent_path = current.clone();
            let mut found = at_commit(parent, &parent_path)?;
            if found.is_none() {
                let name = String::from_utf8_lossy(&current).into_owned();
                let moved = status::changes(
                    &repo,
                    Target::Trees(Some(repo.commit(parent)?.tree), Some(commit.tree)),
                    &[],
                    true,
                )?
                .into_iter()
                .find(|c| c.path == name)
                .and_then(|c| c.old_path);
                if let Some(old) = moved {
                    parent_path = old.into_bytes();
                    found = at_commit(parent, &parent_path)?;
                }
            }
            let Some(before) = found else { continue };
            if before == here {
                work.push((*parent, std::mem::take(&mut lines), parent_path));
                break;
            }
            let (a, b) = (diff::lines(&before), diff::lines(&here));
            let marks = diff::diff_lines(&a, &b);
            let kept_a: Vec<usize> = (0..a.len()).filter(|i| !marks.removed[*i]).collect();
            let kept_b: Vec<usize> = (0..b.len()).filter(|i| !marks.added[*i]).collect();
            let map: HashMap<usize, usize> = kept_b.into_iter().zip(kept_a).collect();
            let (passed, rest): (Vec<_>, Vec<_>) = lines.into_iter().partition(|(_, n)| map.contains_key(n));
            lines = rest;
            work.push((*parent, passed.into_iter().map(|(f, n)| (f, map[&n])).collect(), parent_path));
        }
        if !lines.is_empty() {
            file_of.insert(commit_oid, String::from_utf8_lossy(&current).into_owned());
        }
        for (final_index, n) in lines {
            owner[final_index] = Some((commit_oid, n));
        }
    }
    let mut described: BTreeMap<Oid, ()> = BTreeMap::new();
    let mut previous: Option<Oid> = None;
    for (i, line) in final_lines.iter().enumerate() {
        let (oid, original) = owner[i].unwrap_or((Oid::ZERO, i));
        let mut group = 1;
        while owner.get(i + group).is_some_and(|o| o.map(|(c, _)| c) == Some(oid)) && previous != Some(oid) {
            group += 1;
        }
        if previous == Some(oid) {
            outln!("{oid} {} {}", original + 1, i + 1);
        } else {
            outln!("{oid} {} {} {group}", original + 1, i + 1);
        }
        previous = Some(oid);
        if described.insert(oid, ()).is_none() {
            if oid == Oid::ZERO {
                let local = crate::object::Signature::now("", "").offset;
                let zone =
                    format!("{}{:02}{:02}", if local < 0 { '-' } else { '+' }, local.abs() / 60, local.abs() % 60);
                outln!(
                    "author Not Committed Yet\nauthor-mail <not.committed.yet>\nauthor-time {}\nauthor-tz {zone}",
                    now()
                );
                outln!(
                    "committer Not Committed Yet\ncommitter-mail <not.committed.yet>\ncommitter-time {}\ncommitter-tz {zone}",
                    now()
                );
                outln!("summary Version of {path} from {path}\nfilename {path}");
            } else {
                let c = repo.commit(&oid)?;
                let tz = |o: i32| format!("{}{:02}{:02}", if o < 0 { '-' } else { '+' }, o.abs() / 60, o.abs() % 60);
                outln!(
                    "author {}\nauthor-mail <{}>\nauthor-time {}\nauthor-tz {}",
                    c.author.name,
                    c.author.email,
                    c.author.time,
                    tz(c.author.offset)
                );
                outln!(
                    "committer {}\ncommitter-mail <{}>\ncommitter-time {}\ncommitter-tz {}",
                    c.committer.name,
                    c.committer.email,
                    c.committer.time,
                    tz(c.committer.offset)
                );
                let file = file_of.get(&oid).cloned().unwrap_or_else(|| path.clone());
                outln!("summary {}\nfilename {file}", c.subject());
            }
        }
        outp!("\t{}", String::from_utf8_lossy(line));
        if !line.ends_with(b"\n") {
            outln!();
        }
    }
    let _ = cwd();
    Ok(())
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
