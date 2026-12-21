//! The argument forms the editor and the agent tools send beyond the plain ones: stash with its options, cherry-pick,
//! revert, rebase, merge in its stepwise forms, reset in all its modes, restore and checkout of single paths,
//! branch renames and upstreams, push with delete and lease, fetch of every remote. Each form is run by this
//! library; an option it does not know is an error, never ignored.

use super::{Quiet, client_for, open, outln, report_merge, runtime, take_flag, take_paths, take_value};
use crate::index::Entry;
use crate::ops::{self, MergeOptions, MergeOutcome, Pick, Reset, StashOptions};
use crate::remote::PushMode;
use crate::repo::Flat;
use crate::status;
use crate::{Kind, Oid, Repository, revparse, revwalk, worktree};
use anyhow::{Context, Result, bail, ensure};

/// Runs the command when one of the forms in this file covers it. `false` leaves it to the plain command.
pub(super) fn route(command: &str, args: &mut Vec<String>) -> Result<bool> {
    match command {
        "add" => add(args)?,
        "restore" => restore(args)?,
        "reset" => reset(args)?,
        "switch" | "checkout" => checkout(command, args)?,
        "branch" if branch_form(args) => branch(args)?,
        "merge" => merge(args)?,
        "cherry-pick" => pick(Pick::Cherry, args)?,
        "revert" => pick(Pick::Revert, args)?,
        "rebase" => rebase(args)?,
        "stash" if stash_form(args) => stash(args)?,
        "push" => push(args)?,
        "fetch" | "pull" => fetch(command, args)?,
        "clone" => {
            args.retain(|a| a != "--");
            take_flag(
                args,
                &["-q", "--quiet", "--single-branch", "--no-single-branch", "--no-tags", "--progress", "-v"],
            );
            take_value(args, &["--depth"])?;
            return Ok(false);
        }
        "init" => {
            take_flag(args, &["-q", "--quiet"]);
            return Ok(false);
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Refuses the options nothing has taken.
fn no_options(args: &[String]) -> Result<()> {
    if let Some(a) = args.iter().find(|a| a.starts_with('-') && a.len() > 1 && a.as_str() != "--") {
        bail!("the option {a} is not supported here");
    }
    Ok(())
}

fn specs_of(args: &[String]) -> Result<Vec<Vec<u8>>> {
    args.iter().map(|p| ops::clean_path(p)).collect()
}

fn index_flat(repo: &Repository) -> Result<Flat> {
    Ok(repo.index()?.entries.iter().filter(|e| e.stage() == 0).map(|e| (e.path.clone(), (e.mode, e.oid))).collect())
}

fn flat_of(repo: &Repository, rev: &str) -> Result<Flat> {
    repo.flatten(&repo.tree_of(&revparse::resolve(repo, rev)?)?)
}

fn current_branch(repo: &Repository) -> Option<String> {
    repo.branch().ok().flatten()
}

fn subject_line(repo: &Repository, oid: &Oid) -> String {
    repo.commit(oid).map(|c| c.subject().to_string()).unwrap_or_default()
}

/// Puts what `flat` holds for the chosen paths into the index, the work tree, or both.
fn restore_from(
    repo: &Repository,
    flat: &Flat,
    specs: &[Vec<u8>],
    to_index: bool,
    to_tree: bool,
    prune: bool,
) -> Result<()> {
    let root = repo.workdir()?.to_path_buf();
    let options = repo.options();
    let mut index = repo.index()?;
    let wanted: Vec<(Vec<u8>, (u32, Oid))> =
        flat.iter().filter(|(p, _)| ops::under(p, specs)).map(|(p, v)| (p.clone(), *v)).collect();
    let mut gone: Vec<Vec<u8>> = if prune {
        index
            .entries
            .iter()
            .filter(|e| ops::under(&e.path, specs) && !flat.contains_key(&e.path))
            .map(|e| e.path.clone())
            .collect()
    } else {
        Vec::new()
    };
    gone.dedup();
    ensure!(!wanted.is_empty() || !gone.is_empty(), "the path does not match any file known to git");
    for (path, (mode, oid)) in wanted {
        if mode == crate::object::mode::GITLINK {
            continue;
        }
        let mut entry = Entry { mode, oid, path: path.clone(), ..Entry::default() };
        if to_tree {
            let data = repo.odb.read_kind(&oid, Kind::Blob)?;
            let meta = worktree::write_file(&root, &path, mode, &data, &options)?;
            if to_index {
                entry.set_stat(&meta);
            }
        }
        if to_index {
            index.add(entry);
        }
    }
    for path in gone {
        if to_tree {
            worktree::remove_file(&root, &path)?;
        }
        if to_index {
            index.remove_path(&path);
        }
    }
    if to_index {
        index.write(&repo.index_path())?;
    }
    Ok(())
}

fn add(args: &mut Vec<String>) -> Result<()> {
    let all = take_flag(args, &["-A", "--all"]);
    let update = take_flag(args, &["-u", "--update"]);
    take_flag(args, &["-v", "--verbose", "-f", "--force", "--ignore-errors", "--no-warn-embedded-repo", "-q"]);
    args.retain(|a| a != "--");
    no_options(args)?;
    let repo = open()?;
    if all {
        ops::add_all(&repo)?;
    } else if update {
        let specs = specs_of(args)?;
        let tracked: Vec<String> = status::updated_paths(&repo)?
            .into_iter()
            .filter(|p| specs.is_empty() || ops::under(p.as_bytes(), &specs))
            .collect();
        if !tracked.is_empty() {
            ops::add(&repo, &tracked)?;
        }
    } else {
        ensure!(!args.is_empty(), "nothing specified, nothing added (use -A for everything)");
        ops::add(&repo, args)?;
    }
    Ok(())
}

fn restore(args: &mut Vec<String>) -> Result<()> {
    let staged = take_flag(args, &["--staged", "-S"]);
    let worktree_flag = take_flag(args, &["--worktree", "-W"]);
    let source = take_value(args, &["--source", "-s"])?;
    take_flag(args, &["-q", "--quiet", "--no-progress", "--progress"]);
    args.retain(|a| a != "--");
    no_options(args)?;
    ensure!(!args.is_empty(), "you must specify path(s) to restore");
    let repo = open()?;
    let specs = specs_of(args)?;
    let to_tree = worktree_flag || !staged;
    match source {
        None if staged => {
            ops::unstage(&repo, args)?;
            if to_tree {
                restore_from(&repo, &index_flat(&repo)?, &specs, false, true, false)?;
            }
        }
        None => restore_from(&repo, &index_flat(&repo)?, &specs, false, true, false)?,
        Some(rev) => restore_from(&repo, &flat_of(&repo, &rev)?, &specs, staged, to_tree, true)?,
    }
    Ok(())
}

fn reset(args: &mut Vec<String>) -> Result<()> {
    let how = if take_flag(args, &["--hard"]) {
        Reset::Hard
    } else if take_flag(args, &["--soft"]) {
        Reset::Soft
    } else if take_flag(args, &["--keep", "--merge"]) {
        Reset::Keep
    } else {
        take_flag(args, &["--mixed"]);
        Reset::Mixed
    };
    take_flag(args, &["-q", "--quiet", "--no-refresh", "--refresh"]);
    let explicit = args.iter().any(|a| a == "--");
    let mut paths = take_paths(args);
    no_options(args)?;
    let repo = open()?;
    let mut rev = args.first().cloned();
    if !explicit && let Some(first) = &rev {
        if revparse::commit(&repo, first).is_err() {
            paths = std::mem::take(args);
            rev = None;
        }
    }
    if !paths.is_empty() {
        ensure!(how == Reset::Mixed, "a reset with paths takes no mode");
        let specs = specs_of(&paths)?;
        let flat = match &rev {
            Some(r) => flat_of(&repo, r)?,
            None if repo.head()?.is_some() => repo.head_flat()?,
            None => Flat::new(),
        };
        return restore_from(&repo, &flat, &specs, true, false, true);
    }
    let target = revparse::commit(&repo, rev.as_deref().unwrap_or("HEAD"))?;
    ops::reset(&repo, target, how)?;
    if how == Reset::Hard {
        outln!("HEAD is now at {} {}", target.short(7), subject_line(&repo, &target));
    }
    Ok(())
}

/// Makes `name` follow `upstream`: a remote-tracking branch (`origin/main`) or a local branch.
fn set_tracking(repo: &Repository, name: &str, upstream: &str) -> Result<()> {
    let (remote, merge) = if repo.refs.resolve(&format!("refs/remotes/{upstream}"))?.is_some() {
        let (remote, branch) = upstream.split_once('/').context("the upstream names no remote")?;
        (remote.to_string(), format!("refs/heads/{branch}"))
    } else if repo.refs.resolve(&format!("refs/heads/{upstream}"))?.is_some() {
        (".".to_string(), format!("refs/heads/{upstream}"))
    } else {
        bail!("the requested upstream branch '{upstream}' does not exist");
    };
    let config = repo.common_dir.join("config");
    crate::config::set(&config, &format!("branch.{name}.remote"), Some(&remote))?;
    crate::config::set(&config, &format!("branch.{name}.merge"), Some(&merge))?;
    Ok(())
}

fn checkout(command: &str, args: &mut Vec<String>) -> Result<()> {
    for flag in args.iter_mut() {
        if matches!(flag.as_str(), "-qb" | "-qc" | "-qB") {
            *flag = format!("-{}", &flag[2..]);
        }
    }
    let create = take_flag(args, &["-c", "-b", "--create"]);
    let force_create = take_flag(args, &["-B", "-C", "--force-create"]);
    let detach = take_flag(args, &["--detach"]);
    let ours = take_flag(args, &["--ours"]);
    let theirs = take_flag(args, &["--theirs"]);
    let track = take_flag(args, &["--track", "-t"]);
    let no_track = take_flag(args, &["--no-track"]);
    take_flag(args, &["-q", "--quiet", "--progress", "--no-progress"]);
    let dashes = args.iter().any(|a| a == "--");
    let paths = take_paths(args);
    no_options(args)?;
    let repo = open()?;
    if dashes || ours || theirs {
        let specs = specs_of(&paths)?;
        ensure!(!specs.is_empty(), "name the paths to check out");
        if ours || theirs {
            let stage = if ours { 2 } else { 3 };
            let root = repo.workdir()?.to_path_buf();
            let options = repo.options();
            let index = repo.index()?;
            let mut found = false;
            for e in index.entries.iter().filter(|e| e.stage() == stage && ops::under(&e.path, &specs)) {
                let data = repo.odb.read_kind(&e.oid, Kind::Blob)?;
                worktree::write_file(&root, &e.path, e.mode, &data, &options)?;
                found = true;
            }
            ensure!(found, "the path is not in conflict, or the side you asked for does not have it");
            return Ok(());
        }
        return match args.first() {
            Some(rev) => restore_from(&repo, &flat_of(&repo, rev)?, &specs, true, true, false),
            None => restore_from(&repo, &index_flat(&repo)?, &specs, false, true, false),
        };
    }
    let name = args.first().context("name a branch")?.clone();
    if create || force_create {
        let start = args.get(1).cloned();
        if start.is_none() && !force_create {
            ops::switch(&repo, &name, true)?;
        } else {
            let start_oid = start.as_deref().map(|s| revparse::commit(&repo, s)).transpose()?;
            ops::create_branch(&repo, &name, start_oid, force_create)?;
            ops::switch(&repo, &name, false)?;
        }
        if let Some(s) = &start {
            let remote_start = repo.refs.resolve(&format!("refs/remotes/{s}"))?.is_some();
            if (track || remote_start) && !no_track {
                set_tracking(&repo, &name, s)?;
            }
        }
        outln!("Switched to a new branch '{name}'");
        return Ok(());
    }
    let is_branch = repo.refs.resolve(&format!("refs/heads/{name}"))?.is_some();
    let on_remote = repo.refs.list("refs/remotes/")?.iter().any(|(r, _)| r.ends_with(&format!("/{name}")));
    if detach || (command == "checkout" && !is_branch && !on_remote && revparse::commit(&repo, &name).is_ok()) {
        let target = revparse::commit(&repo, &name)?;
        ops::detach(&repo, target)?;
        outln!("HEAD is now at {} {}", target.short(7), subject_line(&repo, &target));
    } else {
        ops::switch(&repo, &name, false)?;
        outln!("Switched to branch '{name}'");
    }
    Ok(())
}

fn branch_form(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-m" | "-M"
                | "--move"
                | "--show-current"
                | "-u"
                | "--unset-upstream"
                | "-a"
                | "--all"
                | "-r"
                | "--remotes"
                | "-v"
                | "-vv"
                | "--verbose"
                | "--list"
                | "-f"
                | "--force"
                | "--track"
                | "-t"
                | "--no-track"
        ) || a.starts_with("--set-upstream-to")
    })
}

fn wildcard(pattern: &str, text: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == text,
        Some((head, tail)) => {
            text.starts_with(head) && (0..=text.len() - head.len()).any(|i| wildcard(tail, &text[head.len() + i..]))
        }
    }
}

fn branch(args: &mut Vec<String>) -> Result<()> {
    let rename = take_flag(args, &["-m", "-M", "--move"]);
    let show = take_flag(args, &["--show-current"]);
    let unset = take_flag(args, &["--unset-upstream"]);
    let upstream = take_value(args, &["-u", "--set-upstream-to"])?;
    let all = take_flag(args, &["-a", "--all"]);
    let remotes = take_flag(args, &["-r", "--remotes"]);
    let verbose = take_flag(args, &["-v", "-vv", "--verbose"]);
    let list = take_flag(args, &["--list"]);
    let force = take_flag(args, &["-f", "--force"]);
    let track = take_flag(args, &["--track", "-t"]);
    take_flag(args, &["--no-track", "-q", "--quiet"]);
    no_options(args)?;
    let repo = open()?;
    let current = current_branch(&repo);
    if show {
        if let Some(b) = current {
            outln!("{b}");
        }
        return Ok(());
    }
    if rename {
        let (old, new) = match args.as_slice() {
            [new] => (current.context("HEAD is not on a branch")?, new.clone()),
            [old, new] => (old.clone(), new.clone()),
            _ => bail!("give the new name, or the old and the new"),
        };
        return ops::rename_branch(&repo, &old, &new);
    }
    if unset || upstream.is_some() {
        let name = args.first().cloned().or(current).context("name the branch")?;
        if unset {
            let config = repo.common_dir.join("config");
            crate::config::set(&config, &format!("branch.{name}.remote"), None)?;
            crate::config::set(&config, &format!("branch.{name}.merge"), None)?;
            return Ok(());
        }
        return set_tracking(&repo, &name, &upstream.unwrap_or_default());
    }
    if !list && !args.is_empty() && !all && !remotes && !verbose {
        let name = args[0].clone();
        let start_spec = args.get(1).cloned();
        let start = start_spec.as_deref().map(|s| revparse::commit(&repo, s)).transpose()?;
        ops::create_branch(&repo, &name, start, force)?;
        if let Some(s) = &start_spec {
            let remote_start = repo.refs.resolve(&format!("refs/remotes/{s}"))?.is_some();
            if track || remote_start {
                set_tracking(&repo, &name, s)?;
            }
        }
        return Ok(());
    }
    let patterns: Vec<&String> = args.iter().collect();
    let mut rows: Vec<(String, String, Oid)> = Vec::new();
    if !remotes {
        if current.is_none()
            && let Some(head) = repo.head()?
        {
            rows.push((format!("(HEAD detached at {})", head.short(7)), "*".into(), head));
        }
        for (name, oid) in repo.refs.list("refs/heads/")? {
            let short = name.trim_start_matches("refs/heads/").to_string();
            let mark = if current.as_deref() == Some(short.as_str()) { "*" } else { " " };
            rows.push((short, mark.into(), oid));
        }
    }
    if remotes || all {
        for (name, oid) in repo.refs.list("refs/remotes/")? {
            let short = name.trim_start_matches("refs/remotes/");
            if short.ends_with("/HEAD") {
                continue;
            }
            let label = if remotes { short.to_string() } else { format!("remotes/{short}") };
            rows.push((label, " ".into(), oid));
        }
    }
    rows.retain(|(n, ..)| patterns.is_empty() || patterns.iter().any(|p| wildcard(p, n)));
    let width = rows.iter().map(|(n, ..)| n.len()).max().unwrap_or(0);
    for (name, mark, oid) in rows {
        if verbose {
            outln!("{mark} {name:<width$} {} {}", oid.short(7), subject_line(&repo, &oid));
        } else {
            outln!("{mark} {name}");
        }
    }
    Ok(())
}

/// What git calls what is being merged, for the commit message: `branch 'x'`, `remote-tracking branch 'o/x'`,
/// `tag 'v1'`, `commit 'abc'`, followed by ` into <branch>` away from the main branches.
fn merge_label(repo: &Repository, name: &str) -> String {
    let has = |prefix: &str| repo.refs.resolve(&format!("{prefix}{name}")).ok().flatten().is_some();
    let what = if has("refs/heads/") {
        "branch"
    } else if has("refs/remotes/") {
        "remote-tracking branch"
    } else if has("refs/tags/") {
        "tag"
    } else {
        "commit"
    };
    let mut label = format!("{what} '{name}'");
    if let Some(b) = current_branch(repo)
        && b != "main"
        && b != "master"
    {
        label.push_str(&format!(" into {b}"));
    }
    label
}

fn merge(args: &mut Vec<String>) -> Result<()> {
    let ff_only = take_flag(args, &["--ff-only"]);
    let no_ff = take_flag(args, &["--no-ff"]);
    take_flag(args, &["--ff", "--commit"]);
    let no_commit = take_flag(args, &["--no-commit"]);
    let message = take_value(args, &["-m", "--message"])?;
    let cont = take_flag(args, &["--continue"]);
    let abort = take_flag(args, &["--abort"]);
    take_flag(
        args,
        &[
            "--no-edit",
            "--edit",
            "-e",
            "-q",
            "--quiet",
            "--no-verify",
            "-v",
            "--verbose",
            "--no-stat",
            "--stat",
            "-n",
            "--no-progress",
        ],
    );
    no_options(args)?;
    let repo = open()?;
    if abort {
        ensure!(repo.merging().is_some(), "there is no merge to abort");
        return ops::abort_operation(&repo);
    }
    if cont {
        let oid = ops::continue_merge(&repo)?;
        outln!(
            "[{} {}] {}",
            current_branch(&repo).unwrap_or_else(|| "detached HEAD".into()),
            oid.short(7),
            subject_line(&repo, &oid)
        );
        return Ok(());
    }
    ensure!(args.len() == 1, "name one commit to merge; merging several at once is not supported");
    let name = args[0].clone();
    let other = revparse::commit(&repo, &name)?;
    let label = merge_label(&repo, &name);
    let options = MergeOptions { ff_only, no_ff, no_commit, message };
    report_merge(&repo, ops::merge_with(&repo, other, &label, options)?)
}

fn list_conflicts(paths: &[String]) {
    for p in paths {
        outln!("CONFLICT (content): Merge conflict in {p}");
    }
}

fn pick(kind: Pick, args: &mut Vec<String>) -> Result<()> {
    let no_commit = take_flag(args, &["-n", "--no-commit"]);
    let record = take_flag(args, &["-x"]);
    take_flag(args, &["--no-edit", "-e", "--edit", "-q", "--quiet", "--allow-empty", "--keep-redundant-commits"]);
    let cont = take_flag(args, &["--continue"]);
    let abort = take_flag(args, &["--abort", "--skip"]);
    let quit = take_flag(args, &["--quit"]);
    no_options(args)?;
    let repo = open()?;
    if abort {
        return ops::abort_operation(&repo);
    }
    if quit {
        ops::quit_operation(&repo);
        return Ok(());
    }
    if cont {
        if let Some(oid) = ops::continue_pick(&repo)? {
            outln!(
                "[{} {}] {}",
                current_branch(&repo).unwrap_or_else(|| "detached HEAD".into()),
                oid.short(7),
                subject_line(&repo, &oid)
            );
        }
        return Ok(());
    }
    ensure!(!args.is_empty(), "name the commit");
    let mut commits = Vec::new();
    for spec in args.iter() {
        if spec.contains("..") {
            let (from, hide) = revparse::range(&repo, spec)?;
            let mut walked: Vec<Oid> =
                revwalk::log(&repo, &from, &hide, None, usize::MAX)?.into_iter().map(|(o, _)| o).collect();
            walked.reverse();
            commits.extend(walked);
        } else {
            commits.push(revparse::commit(&repo, spec)?);
        }
    }
    for oid in commits {
        match ops::pick(&repo, oid, kind, no_commit, record)? {
            MergeOutcome::Merged(c) => outln!(
                "[{} {}] {}",
                current_branch(&repo).unwrap_or_else(|| "detached HEAD".into()),
                c.short(7),
                subject_line(&repo, &c)
            ),
            MergeOutcome::UpToDate => {
                bail!("the change of {} is already in the current files; nothing to commit", oid.short(7))
            }
            MergeOutcome::Conflicts(paths) => {
                outln!("error: could not apply {}... {}", oid.short(7), subject_line(&repo, &oid));
                list_conflicts(&paths);
                return Err(Quiet.into());
            }
            _ => {}
        }
    }
    Ok(())
}

fn report_rebase(repo: &Repository, outcome: MergeOutcome) -> Result<()> {
    let branch = current_branch(repo);
    match outcome {
        MergeOutcome::UpToDate => outln!("Current branch {} is up to date.", branch.unwrap_or_else(|| "HEAD".into())),
        MergeOutcome::FastForward(oid) => {
            outln!("Fast-forwarded {} to {}.", branch.unwrap_or_else(|| "HEAD".into()), oid.short(7))
        }
        MergeOutcome::Merged(_) => match branch {
            Some(b) => outln!("Successfully rebased and updated refs/heads/{b}."),
            None => outln!("Successfully rebased and updated HEAD."),
        },
        MergeOutcome::Conflicts(paths) => {
            list_conflicts(&paths);
            outln!(
                "Resolve all conflicts manually, mark them as resolved with \"git add\", then run \"git rebase --continue\"."
            );
            return Err(Quiet.into());
        }
        MergeOutcome::Pending => {}
    }
    Ok(())
}

/// Runs `step` with the work tree's changes set aside and brought back after, when `autostash` asks for it.
fn with_autostash(
    repo: &Repository,
    autostash: bool,
    step: impl FnOnce() -> Result<MergeOutcome>,
) -> Result<MergeOutcome> {
    let saved = if autostash { ops::stash_push_with(repo, &StashOptions::default())? } else { None };
    let outcome = step()?;
    if saved.is_some() && !matches!(outcome, MergeOutcome::Conflicts(_)) {
        ops::stash_pop_n(repo, 0, false)?;
    }
    Ok(outcome)
}

fn rebase(args: &mut Vec<String>) -> Result<()> {
    let cont = take_flag(args, &["--continue"]);
    let abort = take_flag(args, &["--abort"]);
    let skip = take_flag(args, &["--skip"]);
    let quit = take_flag(args, &["--quit"]);
    let onto = take_value(args, &["--onto"])?;
    let autostash = take_flag(args, &["--autostash"]);
    take_flag(
        args,
        &[
            "--no-autostash",
            "-q",
            "--quiet",
            "--no-stat",
            "-n",
            "--no-verify",
            "--merge",
            "-m",
            "--no-ff",
            "-f",
            "--force-rebase",
        ],
    );
    no_options(args)?;
    let repo = open()?;
    if abort {
        return ops::rebase_abort(&repo);
    }
    if quit {
        ops::rebase_quit(&repo);
        return Ok(());
    }
    if cont {
        return report_rebase(&repo, ops::rebase_continue(&repo)?);
    }
    if skip {
        return report_rebase(&repo, ops::rebase_skip(&repo)?);
    }
    let upstream_name = match args.first() {
        Some(a) => a.clone(),
        None => {
            let b = current_branch(&repo).context("name the branch to rebase onto")?;
            repo.upstream(&b).with_context(|| format!("{b} has no upstream; name the branch to rebase onto"))?
        }
    };
    if let Some(branch) = args.get(1) {
        ops::switch(&repo, branch, false)?;
    }
    let upstream = revparse::commit(&repo, &upstream_name)?;
    let target = match &onto {
        Some(o) => revparse::commit(&repo, o)?,
        None => upstream,
    };
    let outcome = with_autostash(&repo, autostash, || ops::rebase_onto(&repo, target, upstream))?;
    report_rebase(&repo, outcome)
}

fn stash_form(args: &[String]) -> bool {
    match args.first().map(String::as_str) {
        None => true,
        Some(a) if a.starts_with('-') => true,
        Some(a) => matches!(a, "push" | "save" | "pop" | "apply" | "drop" | "clear" | "branch"),
    }
}

fn stash_number(spec: Option<&String>) -> Result<usize> {
    let Some(spec) = spec else { return Ok(0) };
    let digits = spec.strip_prefix("stash@{").and_then(|s| s.strip_suffix('}')).unwrap_or(spec);
    digits.parse().with_context(|| format!("{spec} does not name a stash"))
}

fn stash(args: &mut Vec<String>) -> Result<()> {
    let sub = if args.is_empty() || args[0].starts_with('-') { "push".to_string() } else { args.remove(0) };
    match sub.as_str() {
        "push" | "save" => {
            let mut message = take_value(args, &["-m", "--message"])?;
            let untracked = take_flag(args, &["-u", "--include-untracked"]);
            let keep_index = take_flag(args, &["-k", "--keep-index"]);
            take_flag(args, &["--no-keep-index", "-q", "--quiet"]);
            let paths = take_paths(args);
            if sub == "save" && message.is_none() && !args.is_empty() {
                message = Some(std::mem::take(args).join(" "));
            }
            no_options(args)?;
            ensure!(args.is_empty(), "the stash takes paths after --");
            let repo = open()?;
            let options = StashOptions { message, untracked, keep_index, paths: specs_of(&paths)? };
            match ops::stash_push_with(&repo, &options)? {
                Some(oid) => {
                    let text = repo.commit(&oid)?.message;
                    outln!("Saved working directory and index state {}", text.lines().next().unwrap_or(""));
                }
                None => outln!("No local changes to save"),
            }
        }
        "pop" | "apply" => {
            let index = take_flag(args, &["--index"]);
            take_flag(args, &["-q", "--quiet"]);
            no_options(args)?;
            let repo = open()?;
            let n = stash_number(args.first())?;
            let oid = ops::stash_at(&repo, n)?;
            let outcome =
                if sub == "pop" { ops::stash_pop_n(&repo, n, index)? } else { ops::stash_apply(&repo, n, index)? };
            if let MergeOutcome::Conflicts(paths) = outcome {
                list_conflicts(&paths);
                outln!("The stash entry is kept in case you need it again.");
                return Err(Quiet.into());
            }
            if sub == "pop" {
                outln!("Dropped refs/stash@{{{n}}} ({oid})");
            }
        }
        "drop" => {
            take_flag(args, &["-q", "--quiet"]);
            no_options(args)?;
            let repo = open()?;
            let n = stash_number(args.first())?;
            let oid = ops::stash_at(&repo, n)?;
            ops::stash_drop(&repo, n)?;
            outln!("Dropped refs/stash@{{{n}}} ({oid})");
        }
        "clear" => {
            let repo = open()?;
            if repo.refs.resolve("refs/stash")?.is_some() {
                repo.refs.delete("refs/stash")?;
            }
            let _ = std::fs::remove_file(repo.common_dir.join("logs").join("refs").join("stash"));
        }
        "branch" => {
            no_options(args)?;
            let name = args.first().context("name the branch")?.clone();
            let repo = open()?;
            let n = stash_number(args.get(1))?;
            ops::stash_branch(&repo, &name, n)?;
            outln!("Switched to a new branch '{name}'");
        }
        other => bail!("unknown stash command {other}"),
    }
    Ok(())
}

fn default_remote(repo: &Repository) -> String {
    current_branch(repo)
        .and_then(|b| repo.config.get(&format!("branch.{b}.remote")).map(str::to_string))
        .filter(|r| r != ".")
        .unwrap_or_else(|| "origin".into())
}

fn push(args: &mut Vec<String>) -> Result<()> {
    let force = take_flag(args, &["--force", "-f"]);
    let lease = match args.iter().position(|a| a == "--force-with-lease" || a.starts_with("--force-with-lease=")) {
        Some(i) => {
            args.remove(i);
            true
        }
        None => false,
    };
    let delete = take_flag(args, &["--delete", "-d"]);
    let set_upstream = take_flag(args, &["-u", "--set-upstream"]);
    take_flag(args, &["--no-verify", "-q", "--quiet", "-v", "--verbose", "--progress", "--no-progress", "--porcelain"]);
    args.retain(|a| a != "--");
    no_options(args)?;
    let repo = open()?;
    let remote = args.first().cloned().unwrap_or_else(|| default_remote(&repo));
    let mut specs: Vec<String> = args.iter().skip(1).cloned().collect();
    if specs.is_empty() {
        specs.push(current_branch(&repo).context("name the branch to push")?);
    }
    let url = crate::remote::remote_url(&repo, &remote)?;
    let auth = crate::credentials::lookup(&url);
    let client = client_for(&url)?;
    let rt = runtime()?;
    for raw in specs {
        let (plus, spec) = match raw.strip_prefix('+') {
            Some(rest) => (true, rest.to_string()),
            None => (false, raw.clone()),
        };
        let (mut local, mut remote_branch, mut removing) = (spec.clone(), spec.clone(), delete);
        if let Some((a, b)) = spec.split_once(':') {
            local = a.to_string();
            remote_branch = b.to_string();
            removing = removing || a.is_empty();
        } else if spec == "HEAD" {
            remote_branch = current_branch(&repo).context("HEAD is not on a branch")?;
        } else if repo.refs.resolve(&format!("refs/heads/{spec}"))?.is_none()
            && repo.refs.resolve(&format!("refs/tags/{spec}"))?.is_some()
        {
            remote_branch = format!("refs/tags/{spec}");
        }
        let mode = if removing {
            PushMode::Delete
        } else if lease {
            PushMode::Lease
        } else if force || plus {
            PushMode::Force
        } else {
            PushMode::Safe
        };
        let report = rt.block_on(crate::remote::push_with(
            &repo,
            &client,
            &remote,
            &local,
            &remote_branch,
            auth.as_ref(),
            mode,
        ))?;
        let shown = report.reference.trim_start_matches("refs/heads/").to_string();
        if removing {
            outln!("To {url}\n - [deleted]         {shown}");
            continue;
        }
        outln!(
            "To {url}\n   {}..{}  {local} -> {shown}",
            report.old.map(|o| o.short(7)).unwrap_or_else(|| "(new)".into()),
            report.new.short(7),
        );
        if set_upstream {
            let config = repo.common_dir.join("config");
            let branch =
                if local == "HEAD" || local.starts_with("refs/") { remote_branch.clone() } else { local.clone() };
            crate::config::set(&config, &format!("branch.{branch}.remote"), Some(&remote))?;
            crate::config::set(
                &config,
                &format!("branch.{branch}.merge"),
                Some(&format!("refs/heads/{remote_branch}")),
            )?;
            outln!("branch '{branch}' set up to track '{remote}/{remote_branch}'.");
        }
    }
    Ok(())
}

fn fetch(command: &str, args: &mut Vec<String>) -> Result<()> {
    let all = take_flag(args, &["--all"]);
    let prune = take_flag(args, &["--prune", "-p"]);
    let ff_only = take_flag(args, &["--ff-only"]);
    let no_ff = take_flag(args, &["--no-ff"]);
    let rebase_flag = take_flag(args, &["--rebase", "-r"]);
    let no_rebase = take_flag(args, &["--no-rebase"]);
    let autostash = take_flag(args, &["--autostash"]);
    take_flag(
        args,
        &[
            "--ff",
            "--no-edit",
            "-q",
            "--quiet",
            "--no-tags",
            "-v",
            "--verbose",
            "--no-stat",
            "--stat",
            "-n",
            "--no-autostash",
            "--progress",
            "--no-progress",
            "--commit",
        ],
    );
    args.retain(|a| a != "--");
    no_options(args)?;
    let repo = open()?;
    let remotes: Vec<String> = if all {
        let names = repo.config.subsections("remote");
        ensure!(!names.is_empty(), "there are no remotes to fetch");
        names
    } else {
        vec![args.first().cloned().unwrap_or_else(|| default_remote(&repo))]
    };
    let rt = runtime()?;
    for remote in &remotes {
        let url = crate::remote::remote_url(&repo, remote)?;
        let auth = crate::credentials::lookup(&url);
        let report = rt.block_on(crate::remote::fetch(&repo, &client_for(&url)?, remote, auth.as_ref(), prune))?;
        for (name, old, new) in &report.updated {
            let short = |o: &Option<Oid>| o.map(|o| o.short(7)).unwrap_or_else(|| "(none)".into());
            outln!(" {}..{}  {name}", short(old), short(new));
        }
    }
    if command != "pull" {
        return Ok(());
    }
    let remote = &remotes[0];
    let branch = current_branch(&repo).context("pull needs a branch (HEAD is detached)")?;
    let (upstream, label) = match args.get(1) {
        Some(b) => (format!("refs/remotes/{remote}/{b}"), crate::remote::pull_label(remote, b)),
        None => {
            let up = repo
                .upstream(&branch)
                .with_context(|| format!("{branch} has no upstream; set branch.{branch}.remote and .merge"))?;
            let name = up.rsplit('/').next().unwrap_or("").to_string();
            (up, crate::remote::pull_label(remote, &name))
        }
    };
    let target = repo.refs.resolve(&upstream)?.with_context(|| format!("{upstream} does not exist"))?;
    let rebase = !no_rebase && (rebase_flag || repo.config.get_bool("pull.rebase").unwrap_or(false));
    if rebase {
        let outcome = with_autostash(&repo, autostash, || ops::rebase_start(&repo, target))?;
        return report_rebase(&repo, outcome);
    }
    let options = MergeOptions { ff_only, no_ff, ..Default::default() };
    report_merge(&repo, ops::merge_with(&repo, target, &label, options)?)
}
