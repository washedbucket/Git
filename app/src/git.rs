//! Everything the app asks of git, written on top of the `git_lib` library.
//! All functions are synchronous and take the repository path; each opens the repository again with
//! `Repository::discover`, so no repository handle lives between calls and the app never holds a stale view of the disk.
//! Errors are `anyhow` errors; `ipc.rs` turns them into strings for the page.
//!
//!
//! Checks:
//!
//! `check_path` rejects empty paths, paths that start with `-`, paths with a NUL byte, absolute paths and any `..`
//! component, so a command can only reach files inside the repository. `check_name` applies git's rules for branch and
//! remote names (no `..`, `@{`, `//`, control characters, `~^:?*[\`, no `.lock` suffix, at most 200 bytes).

use anyhow::{Context, Result, bail, ensure};
use git_lib::status::{Status, Target};
use git_lib::{Oid, Repository, ops, revparse, revwalk};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub fn open(path: &Path) -> Result<Repository> {
    Repository::discover(path).context("this folder is not inside a git repository")
}

pub fn root(path: &Path) -> Result<PathBuf> {
    Ok(open(path)?.workdir()?.to_path_buf())
}

fn check_path(path: &str) -> Result<()> {
    ensure!(!path.is_empty() && !path.starts_with('-') && !path.contains('\0'), "invalid path {path}");
    ensure!(
        !Path::new(path).components().any(|c| matches!(c, std::path::Component::ParentDir))
            && !Path::new(path).is_absolute(),
        "paths must stay inside the repository"
    );
    Ok(())
}

fn check_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 200
            && !name.starts_with('-')
            && !name.starts_with('/')
            && !name.ends_with('/')
            && !name.ends_with(".lock")
            && !name.contains("..")
            && !name.contains("@{")
            && !name.contains("//")
            && name
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')),
        "invalid branch name {name}"
    );
    Ok(())
}

/// Returns the library's `Status`: branch, head, upstream, ahead and behind counts and a list of files with a staged
/// letter, a changed letter, an `untracked` flag and a `conflicted` flag. It serialises to JSON as is.
pub fn status(path: &Path) -> Result<Status> {
    git_lib::status::status(&open(path)?)
}

#[derive(Debug, Clone, Serialize)]
pub struct Diff {
    pub text: String,
    pub files: Vec<(String, u64, u64)>,
    pub added: u64,
    pub removed: u64,
}

fn render(repo: &Repository, changes: &[git_lib::diff::FileChange]) -> Diff {
    let abbrev = |oid: &Oid| repo.odb.shortest(oid, 7);
    let text: String = changes.iter().map(|c| c.patch(&abbrev)).collect();
    let files: Vec<(String, u64, u64)> = changes
        .iter()
        .map(|c| {
            let (added, removed) = c.counts().unwrap_or((0, 0));
            (c.path.clone(), added, removed)
        })
        .collect();
    let added = files.iter().map(|f| f.1).sum();
    let removed = files.iter().map(|f| f.2).sum();
    Diff { text, files, added, removed }
}

fn head_tree(repo: &Repository) -> Result<Option<Oid>> {
    repo.head()?.map(|h| repo.commit(&h).map(|c| c.tree)).transpose()
}

/// `diff` compares the index against `HEAD` (`staged`) or the work tree against the index, optionally for one file.
/// `show` compares a commit with its first parent (rename detection on). Both return `Diff`: the unified patch text, one
/// `(path, added, removed)` triple per file and the totals.
pub fn diff(path: &Path, staged: bool, file: Option<&str>) -> Result<Diff> {
    if let Some(file) = file {
        check_path(file)?;
    }
    let repo = open(path)?;
    let paths: Vec<Vec<u8>> = file.iter().map(|p| ops::clean_path(p)).collect::<Result<_>>()?;
    let target = if staged { Target::IndexAgainstTree(head_tree(&repo)?) } else { Target::WorktreeAgainstIndex };
    let changes = git_lib::status::changes(&repo, target, &paths, false)?;
    Ok(render(&repo, &changes))
}

#[derive(Debug, Clone, Serialize)]
pub struct Node {
    pub id: String,
    pub parents: Vec<String>,
    pub author: String,
    pub date: String,
    pub subject: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Tip {
    pub name: String,
    pub id: String,
    pub remote: bool,
    pub tag: bool,
    pub current: bool,
    pub ahead: u32,
    pub behind: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct Graph {
    pub branch: Option<String>,
    pub head: Option<String>,
    pub tips: Vec<Tip>,
    pub commits: Vec<Node>,
}

/// Lists local branches, remote branches (without `<remote>/HEAD`) and tags as `Tip`s. For branches that are not the
/// current one it also counts commits ahead and behind `HEAD`. Commits are walked from `HEAD` and every branch tip, in
/// date order, up to `limit` (1 to 2000). Tags are shown on the graph but do not add commits to the walk. Each `Node`
/// carries its full id, parent ids, author, ISO date and subject.
pub fn graph(path: &Path, limit: usize) -> Result<Graph> {
    let repo = open(path)?;
    let head = repo.head()?;
    let branch = repo.branch()?;
    let mut tips = Vec::new();
    for (prefix, remote, tag) in
        [("refs/heads/", false, false), ("refs/remotes/", true, false), ("refs/tags/", false, true)]
    {
        for (name, oid) in repo.refs.list(prefix)? {
            let short = name.strip_prefix(prefix).unwrap_or(&name).to_string();
            if remote && short.ends_with("/HEAD") {
                continue;
            }
            let (ahead, behind) = match head {
                Some(h) if h != oid && !tag => revwalk::ahead_behind(&repo, oid, h).unwrap_or((0, 0)),
                _ => (0, 0),
            };
            let current = !remote && !tag && branch.as_deref() == Some(short.as_str());
            tips.push(Tip { current, name: short, id: oid.hex(), remote, tag, ahead, behind });
        }
    }
    let mut from: Vec<Oid> = head.into_iter().collect();
    for tip in tips.iter().filter(|t| !t.tag) {
        if let Ok(oid) = Oid::from_hex(&tip.id)
            && !from.contains(&oid)
        {
            from.push(oid);
        }
    }
    let commits =
        if from.is_empty() { Vec::new() } else { revwalk::log(&repo, &from, &[], None, limit.clamp(1, 2000))? };
    let commits = commits
        .into_iter()
        .map(|(oid, c)| Node {
            id: oid.hex(),
            parents: c.parents.iter().map(Oid::hex).collect(),
            author: c.author.name.clone(),
            date: c.author.iso(),
            subject: c.subject().to_string(),
        })
        .collect();
    Ok(Graph { branch, head: head.map(|h| h.hex()), tips, commits })
}

pub fn show(path: &Path, id: &str) -> Result<Diff> {
    ensure!(id.len() >= 4 && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_hexdigit()), "invalid commit id");
    let repo = open(path)?;
    let oid = revparse::resolve(&repo, id)?;
    // Needs a non-empty message (at most 16 KiB) and at least one staged change. Hooks never run. Returns the new commit id.
    //
    // Remote work:
    //
    // `runtime` is one two-thread async runtime created on first use; `fetch`, `pull` and `push` block on it. `client`
    // builds the network client with an allow-all policy and reads `CASCADE_GIT_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` and
    // `CASCADE_GIT_CA`/`SSL_CERT_FILE`. Credentials come from `git_lib::credentials::lookup` (`CASCADE_GIT_TOKEN`,
    // `GH_TOKEN`/`GITHUB_TOKEN`, `~/.git-credentials`).
    //
    // `fetch` prunes. `pull` is a fetch followed by a merge of the upstream (or `refs/remotes/<remote>/<branch>`) into the
    // current branch with fast-forward allowed; it needs a branch, not a detached `HEAD`. `push` sends the current branch to
    // the branch of the same name on the remote and never forces.
    let commit = repo.commit(&oid)?;
    let parent = commit.parents.first().map(|p| repo.commit(p).map(|c| c.tree)).transpose()?;
    let changes = git_lib::status::changes(&repo, Target::Trees(parent, Some(commit.tree)), &[], true)?;
    Ok(render(&repo, &changes))
}

pub fn switch(path: &Path, branch: &str, create: bool) -> Result<()> {
    check_name(branch)?;
    ops::switch(&open(path)?, branch, create)
}

pub fn stage(path: &Path, paths: &[String]) -> Result<()> {
    ensure!(!paths.is_empty(), "choose files to stage");
    for p in paths {
        check_path(p)?;
    }
    ops::add(&open(path)?, paths).map(|_| ())
}

pub fn unstage(path: &Path, paths: &[String]) -> Result<()> {
    ensure!(!paths.is_empty(), "choose files to unstage");
    for p in paths {
        check_path(p)?;
    }
    ops::unstage(&open(path)?, paths)
}

pub fn commit(path: &Path, message: &str) -> Result<String> {
    let message = message.trim();
    ensure!(!message.is_empty() && message.len() <= 16 * 1024, "write a commit message");
    let status = status(path)?;
    ensure!(status.files.iter().any(|f| f.staged != '.' && !f.untracked), "nothing is staged");
    Ok(ops::commit(&open(path)?, message, false)?.hex())
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build().expect("the async runtime")
    })
}

fn env_value(names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| std::env::var(n).ok()).filter(|v| !v.trim().is_empty())
}

fn client() -> Result<netwrd::client::Client> {
    let mut options = netwrd::client::Options::default();
    if let Some(proxy) = env_value(&["CASCADE_GIT_PROXY", "HTTPS_PROXY", "https_proxy", "ALL_PROXY"]) {
        options.connect.proxy =
            Some(netwrd::proxy::Proxy::parse(&proxy).with_context(|| format!("the proxy {proxy} cannot be used"))?);
    }
    if let Some(file) = env_value(&["CASCADE_GIT_CA", "SSL_CERT_FILE"]) {
        let roots =
            netwrd::tls::certificates(&std::fs::read(&file).with_context(|| format!("could not read {file}"))?)?;
        options.connect.tls = Some(netwrd::tls::client_with(&roots, &[netwrd::tls::HTTP1])?);
    }
    options.read_timeout = std::time::Duration::from_secs(300);
    let policy = netwrd::Policy { mode: netwrd::Mode::Allow, ..Default::default() };
    Ok(netwrd::client::Client::new(policy, netwrd::Destination::Public, options))
}

fn describe_fetch(report: &git_lib::remote::FetchReport) -> String {
    if report.updated.is_empty() {
        return "already up to date".into();
    }
    let short = |o: &Option<Oid>| o.map(|o| o.short(7)).unwrap_or_else(|| "(none)".into());
    report.updated.iter().map(|(name, old, new)| format!("{}..{}  {name}\n", short(old), short(new))).collect()
}

pub fn fetch(path: &Path, remote: &str) -> Result<String> {
    check_name(remote)?;
    let repo = open(path)?;
    let url = git_lib::remote::remote_url(&repo, remote)?;
    let auth = git_lib::credentials::lookup(&url);
    let report = runtime().block_on(git_lib::remote::fetch(&repo, &client()?, remote, auth.as_ref(), true))?;
    Ok(describe_fetch(&report))
}

pub fn pull(path: &Path, remote: &str) -> Result<String> {
    let mut out = fetch(path, remote)?;
    let repo = open(path)?;
    let branch = repo.branch()?.context("pull needs a branch; HEAD is detached")?;
    let upstream = repo.upstream(&branch).unwrap_or_else(|| format!("refs/remotes/{remote}/{branch}"));
    let target = repo.refs.resolve(&upstream)?.with_context(|| format!("{upstream} does not exist on {remote}"))?;
    let merged = match ops::merge(&repo, target, &git_lib::remote::pull_label(remote, &branch), true)? {
        ops::MergeOutcome::UpToDate => "Already up to date.".to_string(),
        ops::MergeOutcome::FastForward(oid) => format!("Fast-forward to {}", oid.short(7)),
        other => format!("{other:?}"),
    };
    out.push_str(&merged);
    Ok(out)
}

pub fn push(path: &Path, remote: &str) -> Result<String> {
    check_name(remote)?;
    let repo = open(path)?;
    let Some(branch) = repo.branch()? else { bail!("push needs a branch; HEAD is detached") };
    check_name(&branch)?;
    let url = git_lib::remote::remote_url(&repo, remote)?;
    let auth = git_lib::credentials::lookup(&url);
    let report =
        runtime().block_on(git_lib::remote::push(&repo, &client()?, remote, &branch, &branch, auth.as_ref(), false))?;
    Ok(format!(
        "To {url}\n   {}..{}  {branch} -> {branch}\n{}",
        report.old.map(|o| o.short(7)).unwrap_or_else(|| "(new)".into()),
        report.new.short(7),
        report.progress.trim()
    ))
}
