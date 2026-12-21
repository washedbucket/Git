//! The engine checked against git itself: what the engine writes must pass `git fsck` and read back the same in git,
//! what git writes (loose, packed, merged) must read the same in the engine, diffs must match `git diff` byte for byte,
//! and fetch, clone and push must work against git's own server programs over HTTP. Skipped when git is not installed.

use git::ops::{self, MergeOutcome};
use git::status::{self, Target};
use git::{Oid, Repository, revparse, revwalk};
use std::path::Path;
use std::process::Command;

fn has_git() -> bool {
    Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Git User")
        .env("GIT_AUTHOR_EMAIL", "git@example.com")
        .env("GIT_COMMITTER_NAME", "Git User")
        .env("GIT_COMMITTER_EMAIL", "git@example.com")
        .args(["-c", "init.defaultBranch=main", "-c", "core.autocrlf=false"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(output.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn engine_repo(dir: &Path) -> Repository {
    let repo = Repository::init(dir, false, "main").unwrap();
    let config = repo.common_dir.join("config");
    git::config::set(&config, "user.name", Some("Engine User")).unwrap();
    git::config::set(&config, "user.email", Some("engine@example.com")).unwrap();
    Repository::discover(dir).unwrap()
}

fn write(dir: &Path, path: &str, text: &str) {
    let full = dir.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, text).unwrap();
}

#[test]
fn commits_made_by_the_engine_pass_git_fsck() {
    if !has_git() {
        return;
    }
    let dir = extras::tmp::tempdir().unwrap();
    let root = dir.path();
    let repo = engine_repo(root);
    write(root, "README.md", "# hello\n");
    write(root, "src/main.rs", "fn main() {}\n");
    write(root, "src/lib/deep.rs", "pub fn x() {}\n");
    write(root, ".gitignore", "target/\n*.log\n");
    write(root, "target/out.bin", "ignored\n");
    write(root, "debug.log", "ignored\n");
    let staged = ops::add_all(&repo).unwrap();
    assert_eq!(staged.len(), 4, "{staged:?}");
    let first = ops::commit(&repo, "First commit\n\nWith a body.", false).unwrap();
    write(root, "src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    std::fs::remove_file(root.join("README.md")).unwrap();
    ops::add(&repo, &["src".into(), "README.md".into()]).unwrap();
    let second = ops::commit(&repo, "Second", false).unwrap();
    git(root, &["fsck", "--strict", "--no-dangling"]);
    assert_eq!(git(root, &["rev-parse", "HEAD"]).trim(), second.hex());
    assert_eq!(git(root, &["rev-parse", "HEAD~1"]).trim(), first.hex());
    assert_eq!(git(root, &["log", "--format=%s", "-n1", "HEAD~1"]).trim(), "First commit");
    assert_eq!(git(root, &["status", "--porcelain"]), "", "git sees a clean tree after the engine's commits");
    assert_eq!(git(root, &["ls-files"]), ".gitignore\nsrc/lib/deep.rs\nsrc/main.rs\n");
    // git's own tree for the index must be the engine's.
    assert_eq!(git(root, &["write-tree"]).trim(), repo.commit(&second).unwrap().tree.hex());
}

#[test]
fn a_packed_history_from_git_reads_the_same() {
    if !has_git() {
        return;
    }
    let dir = extras::tmp::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    for i in 0..30 {
        let body: String = (0..200).map(|n| format!("line {n} {}\n", if n % 17 == i % 17 { i } else { 0 })).collect();
        write(root, "data.txt", &body);
        write(root, &format!("dir{}/f{i}.txt", i % 3), &format!("file {i}\n"));
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", &format!("change {i}")]);
    }
    git(root, &["tag", "-a", "v1", "-m", "version one"]);
    git(root, &["gc", "-q", "--aggressive"]);
    assert!(std::fs::read_dir(root.join(".git/objects/pack")).unwrap().count() >= 2, "git packed the objects");
    let repo = Repository::discover(root).unwrap();
    let ours: Vec<String> = revwalk::log(&repo, &[repo.head().unwrap().unwrap()], &[], None, 1000)
        .unwrap()
        .into_iter()
        .map(|(o, _)| o.hex())
        .collect();
    let theirs: Vec<String> = git(root, &["log", "--format=%H"]).lines().map(str::to_string).collect();
    assert_eq!(ours, theirs);
    let path_ours: Vec<String> = revwalk::log(&repo, &[repo.head().unwrap().unwrap()], &[], Some(b"dir1"), 1000)
        .unwrap()
        .into_iter()
        .map(|(o, _)| o.hex())
        .collect();
    let path_theirs: Vec<String> =
        git(root, &["log", "--format=%H", "--", "dir1"]).lines().map(str::to_string).collect();
    assert_eq!(path_ours, path_theirs);
    assert_eq!(revparse::commit(&repo, "v1~3").unwrap().hex(), git(root, &["rev-parse", "v1~3"]).trim());
    assert_eq!(revparse::resolve(&repo, "HEAD^{tree}").unwrap().hex(), git(root, &["rev-parse", "HEAD^{tree}"]).trim());
    let short = git(root, &["rev-parse", "--short=8", "HEAD~5"]);
    assert_eq!(revparse::commit(&repo, short.trim()).unwrap().hex(), git(root, &["rev-parse", "HEAD~5"]).trim());
    let status = status::status(&repo).unwrap();
    assert!(status.files.is_empty(), "{:?}", status.files);
}

#[test]
fn diffs_match_git_byte_for_byte() {
    if !has_git() {
        return;
    }
    let dir = extras::tmp::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    let original: String = (0..80)
        .map(|n| if n % 10 == 0 { format!("fn block_{n}() {{\n") } else { format!("    let v{n} = {n};\n") })
        .collect();
    write(root, "code.rs", &original);
    write(root, "gone.txt", "bye\n");
    write(root, "same.txt", "unchanged\n");
    write(root, "tail.txt", "no newline at the end");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "base"]);
    let changed = original
        .replace("let v13 = 13;", "let v13 = 1300;")
        .replace("    let v47 = 47;\n", "")
        .replace("let v71 = 71;", "let v71 = 71;\n    let extra = true;");
    write(root, "code.rs", &changed);
    std::fs::remove_file(root.join("gone.txt")).unwrap();
    write(root, "new.txt", "fresh\nlines\n");
    write(root, "tail.txt", "no newline at the end, changed");
    git(root, &["add", "new.txt"]);
    let repo = Repository::discover(root).unwrap();
    let abbrev = |oid: &Oid| repo.odb.shortest(oid, 7);
    let unstaged: String = status::changes(&repo, Target::WorktreeAgainstIndex, &[], false)
        .unwrap()
        .iter()
        .map(|c| c.patch(&abbrev))
        .collect();
    assert_eq!(unstaged, git(root, &["diff", "--no-color", "--no-ext-diff"]));
    let staged: String = status::changes(
        &repo,
        Target::IndexAgainstTree(Some(repo.commit(&repo.head().unwrap().unwrap()).unwrap().tree)),
        &[],
        false,
    )
    .unwrap()
    .iter()
    .map(|c| c.patch(&abbrev))
    .collect();
    assert_eq!(staged, git(root, &["diff", "--cached", "--no-color", "--no-ext-diff"]));
    let status = status::status(&repo).unwrap();
    let letters: Vec<(String, char, char)> =
        status.files.iter().map(|f| (f.path.clone(), f.staged, f.changed)).collect();
    assert_eq!(
        letters,
        vec![
            ("code.rs".into(), '.', 'M'),
            ("gone.txt".into(), '.', 'D'),
            ("new.txt".into(), 'A', '.'),
            ("tail.txt".into(), '.', 'M')
        ]
    );
}

#[test]
fn branches_switch_and_merge_like_git() {
    if !has_git() {
        return;
    }
    let dir = extras::tmp::tempdir().unwrap();
    let root = dir.path();
    let repo = engine_repo(root);
    write(root, "a.txt", "one\ntwo\nthree\nfour\nfive\nsix\nseven\n");
    write(root, "b.txt", "bee\n");
    ops::add_all(&repo).unwrap();
    ops::commit(&repo, "base", false).unwrap();
    ops::switch(&repo, "feature", true).unwrap();
    write(root, "a.txt", "one\ntwo\nthree\nfour\nfive\nsix\nSEVEN\n");
    write(root, "c.txt", "from feature\n");
    ops::add_all(&repo).unwrap();
    let feature = ops::commit(&repo, "feature work", false).unwrap();
    ops::switch(&repo, "main", false).unwrap();
    assert!(!root.join("c.txt").exists(), "switching back removed the feature's file");
    write(root, "a.txt", "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\n");
    ops::add_all(&repo).unwrap();
    ops::commit(&repo, "main work", false).unwrap();
    // A local change in the way of a switch is refused, as git does.
    write(root, "a.txt", "dirty\n");
    assert!(ops::switch(&repo, "feature", false).is_err());
    ops::reset(&repo, repo.head().unwrap().unwrap(), ops::Reset::Hard).unwrap();
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\n");
    let outcome = ops::merge(&repo, feature, "branch 'feature'", false).unwrap();
    let MergeOutcome::Merged(merge) = outcome else { panic!("expected a clean merge, got {outcome:?}") };
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "ONE\ntwo\nthree\nfour\nfive\nsix\nSEVEN\n");
    assert_eq!(std::fs::read_to_string(root.join("c.txt")).unwrap(), "from feature\n");
    git(root, &["fsck", "--strict", "--no-dangling"]);
    assert_eq!(
        git(root, &["rev-list", "--parents", "-n1", "HEAD"]).split_whitespace().count(),
        3,
        "a merge commit has two parents"
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"]).trim(), merge.hex());
    assert_eq!(git(root, &["status", "--porcelain"]), "");
    // A conflicting merge leaves markers and stages like git.
    ops::switch(&repo, "other", true).unwrap();
    write(root, "b.txt", "other bee\n");
    ops::add_all(&repo).unwrap();
    let other = ops::commit(&repo, "other", false).unwrap();
    ops::switch(&repo, "main", false).unwrap();
    write(root, "b.txt", "main bee\n");
    ops::add_all(&repo).unwrap();
    ops::commit(&repo, "main bee", false).unwrap();
    let outcome = ops::merge(&repo, other, "other", false).unwrap();
    assert_eq!(outcome, MergeOutcome::Conflicts(vec!["b.txt".into()]));
    assert_eq!(
        std::fs::read_to_string(root.join("b.txt")).unwrap(),
        "<<<<<<< HEAD\nmain bee\n=======\nother bee\n>>>>>>> other\n"
    );
    let stages = git(root, &["ls-files", "-u"]);
    assert_eq!(stages.lines().count(), 3, "{stages}");
    let st = status::status(&repo).unwrap();
    assert!(st.files.iter().any(|f| f.path == "b.txt" && f.conflicted && f.staged == 'U' && f.changed == 'U'));
    write(root, "b.txt", "resolved bee\n");
    ops::add(&repo, &["b.txt".into()]).unwrap();
    ops::commit(&repo, "Merge other", false).unwrap();
    git(root, &["fsck", "--strict", "--no-dangling"]);
    assert_eq!(git(root, &["rev-list", "--parents", "-n1", "HEAD"]).split_whitespace().count(), 3);
}

#[test]
fn stash_saves_and_restores_changes() {
    if !has_git() {
        return;
    }
    let dir = extras::tmp::tempdir().unwrap();
    let root = dir.path();
    let repo = engine_repo(root);
    write(root, "a.txt", "a\n");
    ops::add_all(&repo).unwrap();
    ops::commit(&repo, "base", false).unwrap();
    write(root, "a.txt", "changed\n");
    assert!(ops::stash_push(&repo, Some("wip")).unwrap().is_some());
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "a\n");
    assert_eq!(git(root, &["stash", "list"]).lines().count(), 1);
    ops::stash_pop(&repo).unwrap();
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "changed\n");
    assert_eq!(git(root, &["status", "--porcelain"]), " M a.txt\n");
}

#[test]
fn received_packs_are_indexed_exactly_like_git() {
    if !has_git() {
        return;
    }
    let dir = extras::tmp::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q"]);
    for i in 0..10 {
        write(root, "f.txt", &"x\n".repeat(100 + i));
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", &format!("c{i}")]);
    }
    git(root, &["repack", "-adq"]);
    let pack_dir = root.join(".git/objects/pack");
    let pack = std::fs::read_dir(&pack_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "pack"))
        .unwrap();
    let bytes = std::fs::read(&pack).unwrap();
    let indexed = git::pack::index(&bytes, &|_| Ok(None)).unwrap();
    assert_eq!(indexed.idx, std::fs::read(pack.with_extension("idx")).unwrap(), "the .idx matches git's byte for byte");
}

/// Serves a bare repository over smart HTTP with git's own upload-pack and receive-pack, on the network stack's server.
async fn serve(bare: std::path::PathBuf) -> String {
    use netwrd::http::Response;
    use netwrd::server::{Limits, serve};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let limits = Limits { max_body: 256 << 20, ..Limits::default() };
    tokio::spawn(serve(
        listener,
        None,
        limits,
        move |request, _| {
            let bare = bare.clone();
            async move {
                let run = |service: &str, advertise: bool, input: Vec<u8>| {
                    let mut command = Command::new("git");
                    command.arg(service.trim_start_matches("git-")).arg("--stateless-rpc");
                    if advertise {
                        command.arg("--advertise-refs");
                    }
                    command.arg(&bare).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
                    let mut child = command.spawn().unwrap();
                    use std::io::Write;
                    child.stdin.take().unwrap().write_all(&input).unwrap();
                    child.wait_with_output().unwrap().stdout
                };
                let path = request.path.trim_start_matches("/repo.git");
                match (request.method.as_str(), path) {
                    ("GET", "/info/refs") => {
                        let service = request.query.get("service").cloned().unwrap_or_default();
                        let mut body = git::protocol::pkt_line(&format!("# service={service}\n"));
                        body.extend_from_slice(b"0000");
                        body.extend(run(&service, true, Vec::new()));
                        let kind: &'static str = if service == "git-upload-pack" {
                            "application/x-git-upload-pack-advertisement"
                        } else {
                            "application/x-git-receive-pack-advertisement"
                        };
                        Response::new(200, kind, body).into()
                    }
                    ("POST", "/git-upload-pack") => Response::new(
                        200,
                        "application/x-git-upload-pack-result",
                        run("git-upload-pack", false, request.body),
                    )
                    .into(),
                    ("POST", "/git-receive-pack") => Response::new(
                        200,
                        "application/x-git-receive-pack-result",
                        run("git-receive-pack", false, request.body),
                    )
                    .into(),
                    _ => Response::text(404, "no").into(),
                }
            }
        },
        std::future::pending(),
    ));
    format!("http://127.0.0.1:{}/repo.git", address.port())
}

#[tokio::test(flavor = "multi_thread")]
async fn clone_fetch_and_push_over_http() {
    if !has_git() {
        return;
    }
    let dir = extras::tmp::tempdir().unwrap();
    let origin = dir.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q"]);
    write(&origin, "hello.txt", "hello\n");
    git(&origin, &["add", "-A"]);
    git(&origin, &["commit", "-q", "-m", "first"]);
    git(&origin, &["tag", "v0"]);
    let bare = dir.path().join("bare.git");
    git(dir.path(), &["clone", "-q", "--bare", origin.to_str().unwrap(), bare.to_str().unwrap()]);
    git(&bare, &["config", "http.receivepack", "true"]);
    let url = serve(bare.clone()).await;
    let policy = netwrd::Policy { mode: netwrd::Mode::Allow, ..Default::default() };
    let client = netwrd::client::Client::new(policy, netwrd::Destination::Loopback, Default::default());
    // Clone.
    let work = dir.path().join("work");
    let repo = git::remote::clone(&client, &url, &work, None, None).await.unwrap();
    assert_eq!(std::fs::read_to_string(work.join("hello.txt")).unwrap(), "hello\n");
    assert_eq!(repo.branch().unwrap().as_deref(), Some("main"));
    assert!(repo.refs.resolve("refs/tags/v0").unwrap().is_some());
    git(&work, &["fsck", "--strict", "--no-dangling"]);
    assert_eq!(git(&work, &["status", "--porcelain"]), "");
    let config = repo.common_dir.join("config");
    git::config::set(&config, "user.name", Some("Engine User")).unwrap();
    git::config::set(&config, "user.email", Some("engine@example.com")).unwrap();
    let repo = Repository::discover(&work).unwrap();
    // Push a new commit.
    write(&work, "hello.txt", "hello\nfrom the engine\n");
    write(&work, "new/file.txt", "new\n");
    ops::add_all(&repo).unwrap();
    let pushed = ops::commit(&repo, "engine commit", false).unwrap();
    let report = git::remote::push(&repo, &client, "origin", "main", "main", None, false).await.unwrap();
    assert_eq!(report.new, pushed);
    assert_eq!(git(&bare, &["rev-parse", "main"]).trim(), pushed.hex());
    git(&bare, &["fsck", "--strict", "--no-dangling"]);
    // Someone else pushes; the engine fetches and fast-forwards.
    let other = dir.path().join("other");
    git(dir.path(), &["clone", "-q", bare.to_str().unwrap(), other.to_str().unwrap()]);
    write(&other, "hello.txt", "hello\nfrom the engine\nand from git\n");
    git(&other, &["commit", "-q", "-am", "git commit"]);
    git(&other, &["push", "-q", "origin", "main"]);
    let theirs = git(&other, &["rev-parse", "HEAD"]).trim().to_string();
    let fetched = git::remote::fetch(&repo, &client, "origin", None, true).await.unwrap();
    assert!(
        fetched
            .updated
            .iter()
            .any(|(name, _, new)| name == "refs/remotes/origin/main" && new.map(|o| o.hex()) == Some(theirs.clone()))
    );
    let st = status::status(&repo).unwrap();
    assert_eq!((st.ahead, st.behind), (0, 1));
    let upstream = repo.refs.resolve("refs/remotes/origin/main").unwrap().unwrap();
    assert!(matches!(ops::merge(&repo, upstream, "origin/main", true).unwrap(), MergeOutcome::FastForward(_)));
    assert_eq!(std::fs::read_to_string(work.join("hello.txt")).unwrap(), "hello\nfrom the engine\nand from git\n");
    // A push that would lose the remote's commits is refused.
    ops::reset(&repo, pushed, ops::Reset::Hard).unwrap();
    write(&work, "x.txt", "x\n");
    ops::add_all(&repo).unwrap();
    ops::commit(&repo, "diverged", false).unwrap();
    assert!(git::remote::push(&repo, &client, "origin", "main", "main", None, false).await.is_err());
}

fn gitx(dir: &Path, args: &[&str]) -> git::cli::Output {
    git::cli::run(dir, args.iter().map(|s| s.to_string()).collect(), b"")
}

fn gitx_ok(dir: &Path, args: &[&str]) -> String {
    let out = gitx(dir, args);
    assert!(out.success(), "gitx {args:?} failed: {}", out.error());
    out.text()
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_forms_over_http() {
    if !has_git() {
        return;
    }
    let dir = extras::tmp::tempdir().unwrap();
    let origin = dir.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q"]);
    write(&origin, "hello.txt", "hello\n");
    git(&origin, &["add", "-A"]);
    git(&origin, &["commit", "-q", "-m", "first"]);
    let bare = dir.path().join("bare.git");
    git(dir.path(), &["clone", "-q", "--bare", origin.to_str().unwrap(), bare.to_str().unwrap()]);
    git(&bare, &["config", "http.receivepack", "true"]);
    let url = serve(bare.clone()).await;
    let work = dir.path().join("work");
    gitx_ok(dir.path(), &["clone", "--", &url, work.to_str().unwrap()]);
    assert_eq!(std::fs::read_to_string(work.join("hello.txt")).unwrap(), "hello\n");
    gitx_ok(&work, &["-c", "user.name=a", "config", "user.name", "Engine User"]);
    gitx_ok(&work, &["config", "user.email", "engine@example.com"]);
    // A new branch pushed with -u tracks its remote branch.
    gitx_ok(&work, &["switch", "-c", "topic"]);
    write(&work, "t.txt", "t\n");
    gitx_ok(&work, &["add", "--", "t.txt"]);
    gitx_ok(&work, &["commit", "-m", "topic work"]);
    gitx_ok(&work, &["push", "-u", "origin", "topic"]);
    assert_eq!(git(&bare, &["rev-parse", "topic"]).trim(), git(&work, &["rev-parse", "HEAD"]).trim());
    assert_eq!(git(&work, &["config", "branch.topic.remote"]).trim(), "origin");
    assert_eq!(git(&work, &["config", "branch.topic.merge"]).trim(), "refs/heads/topic");
    // Rewriting it needs force; the lease holds while nobody else pushed.
    gitx_ok(&work, &["commit", "--amend", "-m", "topic rewritten"]);
    assert!(!gitx(&work, &["push", "origin", "topic"]).success());
    gitx_ok(&work, &["push", "--force-with-lease", "origin", "topic"]);
    assert_eq!(git(&bare, &["rev-parse", "topic"]).trim(), git(&work, &["rev-parse", "HEAD"]).trim());
    // Someone else moves the branch: the lease no longer holds.
    let other = dir.path().join("other");
    git(dir.path(), &["clone", "-q", bare.to_str().unwrap(), other.to_str().unwrap()]);
    git(&other, &["checkout", "-q", "topic"]);
    write(&other, "o.txt", "o\n");
    git(&other, &["add", "-A"]);
    git(&other, &["commit", "-q", "-m", "other"]);
    git(&other, &["push", "-q", "origin", "topic"]);
    gitx_ok(&work, &["commit", "--amend", "-m", "again"]);
    assert!(!gitx(&work, &["push", "--force-with-lease", "origin", "topic"]).success());
    // Fetch everything, then fast-forward a branch.
    gitx_ok(&work, &["fetch", "--all", "--prune"]);
    gitx_ok(&work, &["switch", "main"]);
    git(&other, &["checkout", "-q", "main"]);
    write(&other, "m.txt", "m\n");
    git(&other, &["add", "-A"]);
    git(&other, &["commit", "-q", "-m", "main moved"]);
    git(&other, &["push", "-q", "origin", "main"]);
    gitx_ok(&work, &["pull", "--ff-only"]);
    assert_eq!(std::fs::read_to_string(work.join("m.txt")).unwrap(), "m\n");
    // Deleting a remote branch.
    gitx_ok(&work, &["push", "origin", "--delete", "topic"]);
    assert!(!git(&bare, &["branch", "--list", "topic"]).contains("topic"));
}
