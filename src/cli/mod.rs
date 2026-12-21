//! `gitx` as a library: git's everyday commands and the ones an editor leans on (blame, log with formats, show,
//! for-each-ref, stash, check-ignore, status in porcelain form), run inside this process and answered with their
//! output, so a program needs no git program installed. HTTPS remotes go through the Cascade network stack (a proxy
//! from `HTTPS_PROXY` on this machine or the local network is used, and `SSL_CERT_FILE` adds trusted roots).
//!
//! Output matches git's for the forms that are supported; a form that is not gives an error, never a guess.

use crate::ops::{self, MergeOutcome};
use crate::status::{self, Target};
use crate::{Kind, Oid, Repository, object, revparse, revwalk};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

mod forms;
mod more;

pub const HELP: &str = "usage: gitx <command> [<args>]

  init [<dir>] [--bare] [-b <branch>]     clone <url> [<dir>] [-b <branch>]
  status [-s]                              add <paths>... | -A
  rm [--cached] <paths>...                 restore --staged <paths>...
  commit -m <message> [-a] [--amend]       log [--oneline] [-n <count>] [<range>] [-- <path>]
  diff [--cached] [--stat] [<commit> [<commit>]] [-- <paths>...]
  show [<commit>]                          branch [-d|-D] [<name> [<start>]]
  switch [-c] <branch> | --detach <commit> checkout <branch>|<commit>
  reset [--soft|--mixed|--hard] [<commit>] tag [-a -m <message>] [-d] [<name> [<commit>]]
  merge [--ff-only] <commit>               stash [push [-m <message>]|pop|list]
  fetch [<remote>] [--prune]               pull [<remote>] [--ff-only]
  push [<remote>] [<branch>[:<remote branch>]] [--force]
  remote [-v] | remote add <name> <url> | remote remove <name>
  ls-remote <url>                          ls-files [-s]
  rev-parse <rev>                          cat-file (-p|-t|-s) <object>
  hash-object [-w] <file>                  config [--get] <name> [<value>]
  merge-base <a> <b>                       count-objects
  mcp [--write] [--network]                serve these commands to an agent (Model Context Protocol)
";

pub(crate) fn take_flag(args: &mut Vec<String>, names: &[&str]) -> bool {
    let before = args.len();
    args.retain(|a| !names.contains(&a.as_str()));
    before != args.len()
}

pub(crate) fn take_value(args: &mut Vec<String>, names: &[&str]) -> Result<Option<String>> {
    if let Some(i) = args.iter().position(|a| names.contains(&a.as_str())) {
        ensure_len(args, i + 1)?;
        let value = args.remove(i + 1);
        args.remove(i);
        return Ok(Some(value));
    }
    for name in names.iter().filter(|n| n.starts_with("--")) {
        if let Some(i) = args.iter().position(|a| a.starts_with(&format!("{name}="))) {
            let value = args.remove(i)[name.len() + 1..].to_string();
            return Ok(Some(value));
        }
    }
    Ok(None)
}

fn ensure_len(args: &[String], len: usize) -> Result<()> {
    if args.len() < len + 1 {
        bail!("an option is missing its value");
    }
    Ok(())
}

/// Paths after `--`.
pub(crate) fn take_paths(args: &mut Vec<String>) -> Vec<String> {
    match args.iter().position(|a| a == "--") {
        Some(i) => {
            let paths = args.split_off(i + 1);
            args.pop();
            paths
        }
        None => Vec::new(),
    }
}

thread_local! {
    static OUT: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    static CWD: std::cell::RefCell<PathBuf> = std::cell::RefCell::new(PathBuf::from("."));
    static OVERRIDES: std::cell::RefCell<Vec<(String, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

macro_rules! outln {
    () => { crate::cli::emit(b"\n") };
    ($($arg:tt)*) => {{ let mut s = format!($($arg)*); s.push('\n'); crate::cli::emit(s.as_bytes()) }};
}

macro_rules! outp {
    ($($arg:tt)*) => {{ crate::cli::emit(format!($($arg)*).as_bytes()) }};
}

pub(crate) use {outln, outp};

pub(crate) fn emit(bytes: &[u8]) {
    OUT.with(|o| o.borrow_mut().extend_from_slice(bytes));
}

/// The folder the command runs in; relative paths in its arguments are relative to it.
pub(crate) fn cwd() -> PathBuf {
    CWD.with(|c| c.borrow().clone())
}

pub(crate) fn at(path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() { p.to_path_buf() } else { cwd().join(p) }
}

/// A command that failed without anything to say: its exit status is the answer.
#[derive(Debug)]
struct Quiet;

impl std::fmt::Display for Quiet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("failed")
    }
}

impl std::error::Error for Quiet {}

/// What a command printed and how it ended.
#[derive(Debug, Clone, Default)]
pub struct Output {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    pub fn success(&self) -> bool {
        self.status == 0
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn error(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_string()
    }
}

/// Runs a gitx command in `directory`, in this process: no git program, no shell. `stdin` feeds the commands that
/// read it (`blame --contents -`).
pub fn run(directory: &Path, args: Vec<String>, stdin: &[u8]) -> Output {
    let previous = CWD.with(|c| std::mem::replace(&mut *c.borrow_mut(), directory.to_path_buf()));
    let saved = OUT.with(|o| std::mem::take(&mut *o.borrow_mut()));
    STDIN.with(|s| *s.borrow_mut() = stdin.to_vec());
    OVERRIDES.with(|o| o.borrow_mut().clear());
    let result = dispatch(args);
    OVERRIDES.with(|o| o.borrow_mut().clear());
    let stdout = OUT.with(|o| std::mem::replace(&mut *o.borrow_mut(), saved));
    CWD.with(|c| *c.borrow_mut() = previous);
    match result {
        Ok(()) => Output { status: 0, stdout, stderr: Vec::new() },
        Err(e) if e.downcast_ref::<Quiet>().is_some() => Output { status: 1, stdout, stderr: Vec::new() },
        Err(e) => Output { status: 1, stdout, stderr: format!("fatal: {e:#}\n").into_bytes() },
    }
}

thread_local! {
    static STDIN: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub(crate) fn stdin() -> Vec<u8> {
    STDIN.with(|s| s.borrow().clone())
}

pub(crate) fn open() -> Result<Repository> {
    let mut repo = Repository::discover(&cwd())?;
    OVERRIDES.with(|o| {
        for (name, value) in o.borrow().iter() {
            repo.config.set_override(name, value);
        }
    });
    Ok(repo)
}

fn client() -> Result<netwrd::client::Client> {
    let mut options = netwrd::client::Options::default();
    if let Some(proxy) = ["CASCADE_GIT_PROXY", "HTTPS_PROXY", "https_proxy", "ALL_PROXY"]
        .iter()
        .find_map(|n| std::env::var(n).ok())
        .filter(|p| !p.trim().is_empty())
    {
        options.connect.proxy =
            Some(netwrd::proxy::Proxy::parse(&proxy).with_context(|| format!("the proxy {proxy} cannot be used"))?);
    }
    if let Some(file) =
        ["CASCADE_GIT_CA", "SSL_CERT_FILE"].iter().find_map(|n| std::env::var(n).ok()).filter(|p| !p.trim().is_empty())
    {
        let roots =
            netwrd::tls::certificates(&std::fs::read(&file).with_context(|| format!("could not read {file}"))?)?;
        options.connect.tls = Some(netwrd::tls::client_with(&roots, &[netwrd::tls::HTTP1])?);
    }
    options.read_timeout = std::time::Duration::from_secs(300);
    let policy = netwrd::Policy { mode: netwrd::Mode::Allow, ..Default::default() };
    Ok(netwrd::client::Client::new(policy, netwrd::Destination::Public, options))
}

fn local_client() -> netwrd::client::Client {
    let policy = netwrd::Policy { mode: netwrd::Mode::Allow, ..Default::default() };
    netwrd::client::Client::new(policy, netwrd::Destination::Loopback, Default::default())
}

/// The client for a URL: loopback addresses get a plain-HTTP client, everything else must be HTTPS.
fn client_for(url: &str) -> Result<netwrd::client::Client> {
    let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
    if host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()) || host == "[::1]" {
        return Ok(local_client());
    }
    client()
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build()?)
}

pub(crate) fn abbrev(repo: &Repository) -> impl Fn(&Oid) -> String + '_ {
    move |oid| repo.odb.shortest(oid, 7)
}

fn dispatch(mut args: Vec<String>) -> Result<()> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        outp!("{HELP}");
        return Ok(());
    }
    if args[0] == "--version" || args[0] == "version" {
        outln!("gitx {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // Options in front of the command: `-c name=value` for this run, `-C <folder>` to run somewhere else.
    while args.len() > 1 {
        match args[0].as_str() {
            "-c" => {
                let setting = args.remove(1);
                args.remove(0);
                let (name, value) = setting.split_once('=').unwrap_or((setting.as_str(), "true"));
                OVERRIDES.with(|o| o.borrow_mut().push((name.to_string(), value.to_string())));
            }
            "-C" => {
                let dir = at(&args.remove(1));
                args.remove(0);
                CWD.with(|c| *c.borrow_mut() = dir);
            }
            "--no-pager" | "--no-optional-locks" | "-P" | "--literal-pathspecs" => {
                args.remove(0);
            }
            _ => break,
        }
    }
    if args.is_empty() {
        bail!("give a command");
    }
    let command = args.remove(0);
    if forms::route(&command, &mut args)? {
        return Ok(());
    }
    match command.as_str() {
        "init" => {
            let bare = take_flag(&mut args, &["--bare"]);
            let branch = take_value(&mut args, &["-b", "--initial-branch"])?.unwrap_or_else(|| "main".into());
            let dir = at(args.first().map(String::as_str).unwrap_or("."));
            let repo = Repository::init(&dir, bare, &branch)?;
            outln!("Initialized empty Git repository in {}", repo.git_dir.display());
        }
        "clone" => {
            let branch = take_value(&mut args, &["-b", "--branch"])?;
            let url = args.first().context("give the address to clone")?.clone();
            let dir = match args.get(1) {
                Some(d) => at(d),
                None => at(url.trim_end_matches('/').rsplit('/').next().unwrap_or("repo").trim_end_matches(".git")),
            };
            outln!("Cloning into '{}'...", dir.display());
            let auth = crate::credentials::lookup(&url);
            let repo = runtime()?.block_on(crate::remote::clone(
                &client_for(&url)?,
                &url,
                &dir,
                auth.as_ref(),
                branch.as_deref(),
            ))?;
            let count = repo.odb.all().map(|a| a.len()).unwrap_or(0);
            outln!("Received {count} objects; on branch {}", repo.branch()?.unwrap_or_default());
        }
        "status" => {
            let short = take_flag(&mut args, &["-s", "--short", "--porcelain", "--porcelain=v1"]);
            let with_branch = take_flag(&mut args, &["-b", "--branch"]);
            let nul = take_flag(&mut args, &["-z"]);
            take_flag(&mut args, &["-uall", "--untracked-files=all", "-unormal"]);
            let repo = open()?;
            let st = status::status(&repo)?;
            if short || nul {
                if with_branch {
                    let line = match (&st.branch, &st.head) {
                        (Some(b), Some(_)) => match &st.upstream {
                            Some(up) => {
                                let up = up.trim_start_matches("refs/remotes/");
                                let track = match (st.ahead, st.behind) {
                                    (0, 0) => String::new(),
                                    (a, 0) => format!(" [ahead {a}]"),
                                    (0, b) => format!(" [behind {b}]"),
                                    (a, b) => format!(" [ahead {a}, behind {b}]"),
                                };
                                format!("## {b}...{up}{track}")
                            }
                            None => format!("## {b}"),
                        },
                        (Some(b), None) => format!("## No commits yet on {b}"),
                        (None, _) => "## HEAD (no branch)".to_string(),
                    };
                    if nul { outp!("{line}\0") } else { outln!("{line}") }
                }
                let mut ordered: Vec<_> = st.files.iter().collect();
                ordered.sort_by_key(|f| f.untracked);
                for f in ordered {
                    let (x, y) = if f.untracked {
                        ('?', '?')
                    } else {
                        (
                            f.staged.to_string().replace('.', " ").chars().next().unwrap_or(' '),
                            f.changed.to_string().replace('.', " ").chars().next().unwrap_or(' '),
                        )
                    };
                    match (&f.from, nul) {
                        (Some(from), true) => outp!("{x}{y} {}\0{from}\0", f.path),
                        (None, true) => outp!("{x}{y} {}\0", f.path),
                        (Some(from), false) => outln!("{x}{y} {from} -> {}", f.path),
                        (None, false) => outln!("{x}{y} {}", f.path),
                    }
                }
                return Ok(());
            }
            match &st.branch {
                Some(b) => outln!("On branch {b}"),
                None => outln!("HEAD detached at {}", st.head.as_deref().map(|h| &h[..7]).unwrap_or("(none)")),
            }
            if let Some(up) = &st.upstream {
                match (st.ahead, st.behind) {
                    (0, 0) => outln!("Your branch is up to date with '{up}'."),
                    (a, 0) => {
                        outln!("Your branch is ahead of '{up}' by {a} commit{}.", if a == 1 { "" } else { "s" })
                    }
                    (0, b) => outln!(
                        "Your branch is behind '{up}' by {b} commit{}, and can be fast-forwarded.",
                        if b == 1 { "" } else { "s" }
                    ),
                    (a, b) => outln!(
                        "Your branch and '{up}' have diverged,\nand have {a} and {b} different commits each, respectively."
                    ),
                }
            }
            if st.head.is_none() {
                outln!("\nNo commits yet");
            }
            let word = |c: char| match c {
                'A' => "new file:   ",
                'D' => "deleted:    ",
                'R' => "renamed:    ",
                'T' => "typechange: ",
                'U' => "both modified:",
                _ => "modified:   ",
            };
            let staged: Vec<_> = st.files.iter().filter(|f| f.staged != '.' && !f.untracked && !f.conflicted).collect();
            let conflicted: Vec<_> = st.files.iter().filter(|f| f.conflicted).collect();
            let changed: Vec<_> =
                st.files.iter().filter(|f| f.changed != '.' && !f.untracked && !f.conflicted).collect();
            let untracked: Vec<_> = st.files.iter().filter(|f| f.untracked).collect();
            if !staged.is_empty() {
                outln!("\nChanges to be committed:");
                for f in staged {
                    match &f.from {
                        Some(from) => outln!("\t{}{from} -> {}", word(f.staged), f.path),
                        None => outln!("\t{}{}", word(f.staged), f.path),
                    }
                }
            }
            if !conflicted.is_empty() {
                outln!("\nUnmerged paths:");
                for f in conflicted {
                    outln!("\tboth modified:   {}", f.path);
                }
            }
            if !changed.is_empty() {
                outln!("\nChanges not staged for commit:");
                for f in changed {
                    outln!("\t{}{}", word(f.changed), f.path);
                }
            }
            if !untracked.is_empty() {
                outln!("\nUntracked files:");
                for f in untracked {
                    outln!("\t{}", f.path);
                }
            }
            if st.files.is_empty() {
                outln!("\nnothing to commit, working tree clean");
            }
        }
        "mv" => {
            take_flag(&mut args, &["-f", "-k"]);
            let [from, to] = &args[..] else { bail!("usage: mv <source> <destination>") };
            let base = cwd();
            let source = base.join(from);
            let mut target = base.join(to);
            if target.is_dir() {
                target = target.join(source.file_name().context("source has no name")?);
            }
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(&source, &target)?;
            let repo = open()?;
            let new_name = target.strip_prefix(&base).unwrap_or(&target).to_string_lossy().replace('\\', "/");
            ops::remove(&repo, &[from.clone()], true)?;
            ops::add(&repo, &[new_name])?;
        }
        "rm" => {
            let cached = take_flag(&mut args, &["--cached"]);
            take_flag(&mut args, &["-r"]);
            for path in ops::remove(&open()?, &args, cached)? {
                outln!("rm '{path}'");
            }
        }
        "commit" => {
            args = args
                .into_iter()
                .flat_map(|a| match a.as_str() {
                    "-am" => vec!["-a".to_string(), "-m".to_string()],
                    "-qm" => vec!["-q".to_string(), "-m".to_string()],
                    "-qam" | "-aqm" => vec!["-q".to_string(), "-a".to_string(), "-m".to_string()],
                    _ => vec![a],
                })
                .collect();
            let all = take_flag(&mut args, &["-a", "--all"]);
            let amend = take_flag(&mut args, &["--amend"]);
            let mut messages = Vec::new();
            while let Some(m) = take_value(&mut args, &["-m", "--message"])? {
                messages.push(m);
            }
            let allow_empty = take_flag(&mut args, &["--allow-empty"]);
            take_flag(&mut args, &["--no-edit", "--no-verify", "-q", "--quiet", "--no-gpg-sign", "-n"]);
            if messages.is_empty() && !amend {
                bail!("give a message with -m");
            }
            let repo = open()?;
            if messages.is_empty() {
                let head = repo.head()?.context("there is no commit to amend")?;
                messages.push(repo.commit(&head)?.message);
            }
            if all {
                // Only what changed: handing every tracked path to `add` costs the square of the file count.
                let tracked = status::updated_paths(&repo)?;
                if !tracked.is_empty() {
                    ops::add(&repo, &tracked)?;
                }
            }
            if !amend && !allow_empty && repo.merging().is_none() && !status::anything_staged(&repo)? {
                bail!("nothing to commit (use add to stage changes)");
            }
            let oid = ops::commit(&repo, &messages.join("\n\n"), amend)?;
            let commit = repo.commit(&oid)?;
            outln!(
                "[{} {}] {}",
                repo.branch()?.unwrap_or_else(|| "detached HEAD".into()),
                oid.short(7),
                commit.subject()
            );
        }
        "log"
            if args.iter().any(|a| {
                a.starts_with("--format")
                    || a.starts_with("--pretty")
                    || a.starts_with("--skip")
                    || a.starts_with("--grep")
                    || a == "--all"
                    || a == "--follow"
                    || a == "--name-status"
                    || (a.starts_with("-n") && a.len() > 2)
                    || a == "--graph"
                    || a.starts_with("--decorate")
                    || (a.len() > 1 && a.starts_with('-') && a[1..].chars().all(|c| c.is_ascii_digit()))
            }) =>
        {
            more::log(args)?
        }
        "show" if args.iter().any(|a| a.starts_with("--") || a == "-M" || a.contains(':')) => more::show(args)?,
        "log" => {
            let oneline = take_flag(&mut args, &["--oneline"]);
            let count =
                take_value(&mut args, &["-n", "--max-count"])?.map(|n| n.parse()).transpose()?.unwrap_or(usize::MAX);
            let paths = take_paths(&mut args);
            let repo = open()?;
            let spec = args.first().map(String::as_str).unwrap_or("HEAD");
            let (from, hide) = revparse::range(&repo, spec)?;
            let path = paths.first().map(|p| ops::clean_path(p)).transpose()?;
            for (oid, commit) in revwalk::log(&repo, &from, &hide, path.as_deref(), count)? {
                if oneline {
                    outln!("{} {}", repo.odb.shortest(&oid, 7), commit.subject());
                    continue;
                }
                outln!("commit {oid}");
                if commit.parents.len() > 1 {
                    outln!("Merge: {}", commit.parents.iter().map(|p| p.short(7)).collect::<Vec<_>>().join(" "));
                }
                outln!("Author: {} <{}>", commit.author.name, commit.author.email);
                outln!("Date:   {}\n", commit.author.iso());
                for line in commit.message.trim_end().lines() {
                    outln!("    {line}");
                }
                outln!();
            }
        }
        "diff" => {
            let cached = take_flag(&mut args, &["--cached", "--staged"]);
            let numstat = take_flag(&mut args, &["--numstat"]);
            let stat = match args.iter().position(|a| a == "--stat" || a.starts_with("--stat=")) {
                Some(i) => {
                    args.remove(i);
                    true
                }
                None => false,
            };
            let mut context = 3usize;
            if let Some(n) = take_value(&mut args, &["--unified", "-U"])? {
                context = n.parse().context("--unified wants a number")?;
            }
            if let Some(i) = args.iter().position(|a| a.starts_with("-U") && a.len() > 2) {
                context = args.remove(i)[2..].parse().context("-U wants a number")?;
            }
            let renames = !take_flag(&mut args, &["--no-renames"]);
            let names = take_flag(&mut args, &["--name-only"]);
            let statuses = take_flag(&mut args, &["--name-status"]);
            let nul = take_flag(&mut args, &["-z"]);
            let filter = take_value(&mut args, &["--diff-filter"])?;
            take_flag(
                &mut args,
                &["-M", "--binary", "--no-color", "--no-ext-diff", "--no-textconv", "--full-index", "-p", "--patch"],
            );
            let paths: Vec<Vec<u8>> =
                take_paths(&mut args).iter().map(|p| ops::clean_path(p)).collect::<Result<_>>()?;
            let repo = open()?;
            if filter.as_deref() == Some("U") {
                let mut seen = Vec::new();
                for e in repo.index()?.entries.iter().filter(|e| e.stage() > 0) {
                    if !seen.contains(&e.path_str()) {
                        seen.push(e.path_str());
                    }
                }
                for path in seen {
                    if nul { outp!("{path}\0") } else { outln!("{path}") }
                }
                return Ok(());
            }
            let head_tree = repo.head()?.map(|h| repo.commit(&h).map(|c| c.tree)).transpose()?;
            if let Some(i) = args.iter().position(|a| a.contains("..")) {
                let spec = args.remove(i);
                let (a, b) = match spec.split_once("...") {
                    Some((a, b)) => {
                        let (x, y) = (
                            revparse::commit(&repo, if a.is_empty() { "HEAD" } else { a })?,
                            revparse::commit(&repo, if b.is_empty() { "HEAD" } else { b })?,
                        );
                        (revwalk::merge_base(&repo, x, y)?.unwrap_or(x).to_string(), y.to_string())
                    }
                    None => {
                        let (a, b) = spec.split_once("..").unwrap_or((&spec, ""));
                        (
                            if a.is_empty() { "HEAD".into() } else { a.to_string() },
                            if b.is_empty() { "HEAD".into() } else { b.to_string() },
                        )
                    }
                };
                args.insert(i, b);
                args.insert(i, a);
            }
            let target = match (args.first(), args.get(1)) {
                (Some(a), Some(b)) => Target::Trees(
                    Some(repo.tree_of(&revparse::resolve(&repo, a)?)?),
                    Some(repo.tree_of(&revparse::resolve(&repo, b)?)?),
                ),
                (Some(a), None) if cached => {
                    Target::IndexAgainstTree(Some(repo.tree_of(&revparse::resolve(&repo, a)?)?))
                }
                (Some(a), None) => Target::WorktreeAgainstTree(Some(repo.tree_of(&revparse::resolve(&repo, a)?)?)),
                (None, _) if cached => Target::IndexAgainstTree(head_tree),
                (None, _) => Target::WorktreeAgainstIndex,
            };
            let changes = status::changes(&repo, target, &paths, renames)?;
            if names || statuses {
                outp!("{}", more::name_status(&changes, names, nul));
                return Ok(());
            }
            let short = abbrev(&repo);
            if stat {
                outp!("{}", more::stat_text(&changes));
                return Ok(());
            }
            for change in changes {
                if numstat {
                    match change.counts() {
                        Some((a, d)) => outln!("{a}\t{d}\t{}", change.path),
                        None => outln!("-\t-\t{}", change.path),
                    }
                } else {
                    outp!("{}", change.patch_context(&short, context));
                }
            }
        }
        "show" => {
            let repo = open()?;
            let oid = revparse::commit(&repo, args.first().map(String::as_str).unwrap_or("HEAD"))?;
            let commit = repo.commit(&oid)?;
            outln!(
                "commit {oid}\nAuthor: {} <{}>\nDate:   {}\n",
                commit.author.name,
                commit.author.email,
                commit.author.iso()
            );
            for line in commit.message.trim_end().lines() {
                outln!("    {line}");
            }
            outln!();
            let parent = commit.parents.first().map(|p| repo.commit(p).map(|c| c.tree)).transpose()?;
            let short = abbrev(&repo);
            for change in status::changes(&repo, Target::Trees(parent, Some(commit.tree)), &[], true)? {
                outp!("{}", change.patch(&short));
            }
        }
        "branch" => {
            let delete = take_flag(&mut args, &["-d", "--delete"]);
            let force_delete = take_flag(&mut args, &["-D"]);
            let repo = open()?;
            if delete || force_delete {
                for name in &args {
                    ops::delete_branch(&repo, name, force_delete)?;
                    outln!("Deleted branch {name}.");
                }
            } else if let Some(name) = args.first() {
                let start = args.get(1).map(|s| revparse::commit(&repo, s)).transpose()?;
                ops::create_branch(&repo, name, start, false)?;
            } else {
                for (name, current) in ops::branches(&repo)? {
                    outln!("{} {name}", if current { '*' } else { ' ' });
                }
            }
        }
        "tag" => {
            let delete = take_flag(&mut args, &["-d", "--delete"]);
            let annotated = take_flag(&mut args, &["-a", "--annotate"]);
            let message = take_value(&mut args, &["-m", "--message"])?;
            let repo = open()?;
            if delete {
                for name in &args {
                    repo.refs.delete(&format!("refs/tags/{name}"))?;
                    outln!("Deleted tag '{name}'");
                }
            } else if let Some(name) = args.first() {
                let target = revparse::resolve(&repo, args.get(1).map(String::as_str).unwrap_or("HEAD"))?;
                if annotated && message.is_none() {
                    bail!("an annotated tag needs a message (-m)");
                }
                ops::tag(&repo, name, target, message.as_deref(), false)?;
            } else {
                for (name, _) in repo.refs.list("refs/tags/")? {
                    outln!("{}", name.trim_start_matches("refs/tags/"));
                }
            }
        }
        "merge-base" => {
            let repo = open()?;
            let (a, b) = (
                revparse::commit(&repo, args.first().context("give two commits")?)?,
                revparse::commit(&repo, args.get(1).context("give two commits")?)?,
            );
            match revwalk::merge_base(&repo, a, b)? {
                Some(base) => outln!("{base}"),
                None => return Err(Quiet.into()),
            }
        }
        "stash" => {
            let sub = args.remove(0);
            let repo = open()?;
            match sub.as_str() {
                "list" => {
                    let format = take_value(&mut args, &["--format", "--pretty"])?;
                    for (i, (_, _, time, message)) in repo.refs.reflog_full("refs/stash").iter().enumerate() {
                        match &format {
                            Some(f) => outln!(
                                "{}",
                                f.replace("%gd", &format!("stash@{{{i}}}"))
                                    .replace("%gs", message)
                                    .replace("%at", &time.to_string())
                                    .replace("%x1f", "\u{1f}")
                            ),
                            None => outln!("stash@{{{i}}}: {message}"),
                        }
                    }
                }
                "show" => {
                    let names = take_flag(&mut args, &["--name-only"]);
                    take_flag(&mut args, &["--name-status", "--patch", "-p"]);
                    let spec = args.first().map(String::as_str).unwrap_or("stash@{0}");
                    let oid = more::resolve(&repo, spec)?;
                    let commit = repo.commit(&oid)?;
                    let base = commit.parents.first().map(|p| repo.commit(p).map(|c| c.tree)).transpose()?;
                    let changes = status::changes(&repo, Target::Trees(base, Some(commit.tree)), &[], true)?;
                    outp!("{}", more::name_status(&changes, names, false));
                }
                other => bail!("unknown stash command {other}"),
            }
        }
        "remote" => {
            let verbose = take_flag(&mut args, &["-v", "--verbose"]);
            let repo = open()?;
            let config = repo.common_dir.join("config");
            match args.first().map(String::as_str) {
                Some("add") => {
                    let (name, url) =
                        (args.get(1).context("name the remote")?, args.get(2).context("give its address")?);
                    crate::refs::check_name(&format!("refs/remotes/{name}"))?;
                    crate::config::set(&config, &format!("remote.{name}.url"), Some(url))?;
                    crate::config::set(
                        &config,
                        &format!("remote.{name}.fetch"),
                        Some(&format!("+refs/heads/*:refs/remotes/{name}/*")),
                    )?;
                }
                Some("remove") | Some("rm") => {
                    let name = args.get(1).context("name the remote")?;
                    crate::config::remove_section(&config, "remote", Some(name))?;
                    for (r, _) in repo.refs.list(&format!("refs/remotes/{name}/"))? {
                        repo.refs.delete(&r)?;
                    }
                }
                Some("get-url") => {
                    outln!("{}", crate::remote::remote_url(&repo, args.get(1).context("name the remote")?)?)
                }
                _ => {
                    for name in repo.config.subsections("remote") {
                        if verbose {
                            let url = repo.config.get(&format!("remote.{name}.url")).unwrap_or("");
                            outln!("{name}\t{url} (fetch)\n{name}\t{url} (push)");
                        } else {
                            outln!("{name}");
                        }
                    }
                }
            }
        }
        "ls-remote" => {
            let url = args.first().context("give an address")?;
            let auth = crate::credentials::lookup(url);
            for (name, oid) in runtime()?.block_on(crate::remote::ls_remote(&client_for(url)?, url, auth.as_ref()))? {
                outln!("{oid}\t{name}");
            }
        }
        "ls-files" => {
            let stage = take_flag(&mut args, &["-s", "--stage"]);
            let unmatched = take_flag(&mut args, &["--error-unmatch"]);
            take_flag(&mut args, &["-c", "--cached"]);
            if unmatched {
                let entries = open()?.index()?.entries;
                for path in &args {
                    let clean = String::from_utf8_lossy(&ops::clean_path(path)?).into_owned();
                    if !entries.iter().any(|e| e.path_str() == clean) {
                        bail!("pathspec '{path}' did not match any file(s) known to git");
                    }
                }
                for path in &args {
                    outln!("{path}");
                }
                return Ok(());
            }
            for e in open()?.index()?.entries {
                if stage {
                    outln!("{:06o} {} {}\t{}", e.mode, e.oid, e.stage(), e.path_str());
                } else {
                    outln!("{}", e.path_str());
                }
            }
        }
        "rev-parse" => {
            let repo = open()?;
            for spec in &args {
                match spec.as_str() {
                    "--show-toplevel" => outln!("{}", repo.workdir()?.display()),
                    "--git-dir" => outln!("{}", repo.git_dir.display().to_string().trim_start_matches(r"\\?\")),
                    "--is-inside-work-tree" => outln!("{}", repo.workdir().is_ok()),
                    "--abbrev-ref" => {}
                    _ if args.iter().any(|a| a == "--abbrev-ref") => {
                        outln!("{}", repo.branch()?.unwrap_or_else(|| "HEAD".into()))
                    }
                    _ => outln!("{}", revparse::resolve(&repo, spec)?),
                }
            }
        }
        "cat-file" => {
            let pretty = take_flag(&mut args, &["-p"]);
            let kind_only = take_flag(&mut args, &["-t"]);
            let size_only = take_flag(&mut args, &["-s"]);
            let repo = open()?;
            let oid = revparse::resolve(&repo, args.first().context("name an object")?)?;
            let obj = repo.odb.read(&oid)?;
            if kind_only {
                outln!("{}", obj.kind.name());
            } else if size_only {
                outln!("{}", obj.data.len());
            } else if pretty && obj.kind == Kind::Tree {
                for entry in object::parse_tree(&obj.data)? {
                    let kind = if entry.is_tree() {
                        "tree"
                    } else if entry.mode == object::mode::GITLINK {
                        "commit"
                    } else {
                        "blob"
                    };
                    outln!("{:06o} {kind} {}\t{}", entry.mode, entry.oid, String::from_utf8_lossy(&entry.name));
                }
            } else {
                emit(&obj.data);
            }
        }
        "hash-object" => {
            let write = take_flag(&mut args, &["-w"]);
            let data = std::fs::read(at(args.first().context("name a file")?))?;
            let oid = if write { open()?.odb.write(Kind::Blob, &data)? } else { Oid::hash("blob", &data) };
            outln!("{oid}");
        }
        "config" => {
            take_flag(&mut args, &["--get", "--local"]);
            let repo = open()?;
            let name = args.first().context("name a setting")?;
            match args.get(1) {
                Some(value) => crate::config::set(&repo.common_dir.join("config"), name, Some(value))?,
                None => match repo.config.get(name) {
                    Some(v) => outln!("{v}"),
                    None => return Err(Quiet.into()),
                },
            }
        }
        "count-objects" => {
            let repo = open()?;
            outln!("{} objects, {} packs", repo.odb.all()?.len(), repo.odb.pack_count());
        }
        other => more::run(other, args)?,
    }
    Ok(())
}

fn report_merge(repo: &Repository, outcome: MergeOutcome) -> Result<()> {
    match outcome {
        MergeOutcome::UpToDate => outln!("Already up to date."),
        MergeOutcome::FastForward(oid) => outln!("Fast-forward to {} {}", oid.short(7), repo.commit(&oid)?.subject()),
        MergeOutcome::Merged(oid) => outln!("Merge made: {}", oid.short(7)),
        MergeOutcome::Pending => outln!("Automatic merge went well; stopped before committing as requested"),
        MergeOutcome::Conflicts(paths) => {
            for p in &paths {
                outln!("CONFLICT (content): Merge conflict in {p}");
            }
            outln!("Automatic merge failed; fix conflicts and then commit the result.");
            return Err(Quiet.into());
        }
    }
    Ok(())
}
