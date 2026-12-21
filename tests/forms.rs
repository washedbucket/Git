//! The command forms of `git::cli::run` checked against git: each scenario is built with git, copied, then the same
//! command runs once with git and once in this process, and the commits, the index, the references and the work tree
//! that result must be the same. Skipped when git is not installed.

use std::path::{Path, PathBuf};
use std::process::Command;

fn has_git() -> bool {
    Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn env(command: &mut Command, tick: u64) -> &mut Command {
    let date = format!("@{} +0000", 1_700_000_000 + tick * 60);
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
}

fn git(dir: &Path, args: &[&str], tick: u64) -> (bool, String) {
    let out = env(Command::new("git").current_dir(dir).args(["-c", "core.autocrlf=false"]).args(args), tick)
        .output()
        .expect("git runs");
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned())
}

fn must(dir: &Path, args: &[&str], tick: u64) -> String {
    let (ok, out) = git(dir, args, tick);
    assert!(ok, "git {args:?} failed");
    out
}

fn write(dir: &Path, path: &str, text: &str) {
    std::fs::write(dir.join(path), text).unwrap();
}

fn commit_file(dir: &Path, path: &str, text: &str, message: &str, tick: &mut u64) {
    *tick += 1;
    write(dir, path, text);
    must(dir, &["add", path], *tick);
    must(dir, &["commit", "-qm", message], *tick);
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn files(dir: &Path, base: &Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if entry.file_name() == ".git" {
            continue;
        }
        if path.is_dir() {
            files(&path, base, out);
        } else {
            let name = path.strip_prefix(base).unwrap().display().to_string();
            out.push(format!("{name}: {}", std::fs::read_to_string(&path).unwrap_or_default().replace('\n', "|")));
        }
    }
}

fn state(dir: &Path) -> String {
    let mut text = String::new();
    for args in [
        &["rev-parse", "HEAD"][..],
        &["symbolic-ref", "-q", "HEAD"],
        &["status", "--porcelain=v1", "-uall"],
        &["log", "--all", "--format=%H %s"],
        &["ls-files", "-s"],
        &["stash", "list"],
        &["config", "--list", "--local"],
    ] {
        let (_, out) = git(dir, args, 0);
        text.push_str(&out);
        text.push('\n');
    }
    for marker in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "rebase-merge"] {
        text.push_str(&format!("{marker}={}\n", dir.join(".git").join(marker).exists()));
    }
    let mut list = Vec::new();
    files(dir, dir, &mut list);
    list.sort();
    text.push_str(&list.join("\n"));
    text
}

/// A history with a side branch: `main` has a.txt three times over, `feat` branched one commit back and changed
/// b.txt and added c.txt.
fn base(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    must(dir, &["init", "-q", "-b", "main"], 0);
    let mut tick = 0;
    commit_file(dir, "a.txt", "one\n", "one", &mut tick);
    commit_file(dir, "b.txt", "two\n", "two", &mut tick);
    commit_file(dir, "a.txt", "three\n", "a three", &mut tick);
    must(dir, &["checkout", "-q", "-b", "feat", "HEAD~1"], tick);
    commit_file(dir, "c.txt", "cc\n", "feat c", &mut tick);
    commit_file(dir, "b.txt", "TWO\n", "feat b", &mut tick);
    must(dir, &["checkout", "-q", "main"], tick);
}

static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn scenario(name: &str, prepare: &dyn Fn(&Path), commands: &[&[&str]]) {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let root = extras::tmp::tempdir().unwrap();
    let (a, b): (PathBuf, PathBuf) = (root.path().join("a"), root.path().join("b"));
    base(&a);
    prepare(&a);
    git(&a, &["status", "--short"], 0);
    copy(&a, &b);
    for (i, args) in commands.iter().enumerate() {
        let tick = 100 + i as u64;
        let (real_ok, _) = git(&a, args, tick);
        let mut owned: Vec<String> = vec!["-c".into(), "core.autocrlf=false".into()];
        owned.extend(args.iter().map(|s| s.to_string()));
        for (k, v) in [
            ("GIT_AUTHOR_NAME", "t"),
            ("GIT_AUTHOR_EMAIL", "t@t"),
            ("GIT_COMMITTER_NAME", "t"),
            ("GIT_COMMITTER_EMAIL", "t@t"),
        ] {
            unsafe { std::env::set_var(k, v) };
        }
        let date = format!("@{} +0000", 1_700_000_000 + tick * 60);
        unsafe {
            std::env::set_var("GIT_AUTHOR_DATE", &date);
            std::env::set_var("GIT_COMMITTER_DATE", &date);
        }
        let ours = git::cli::run(&b, owned, b"");
        assert_eq!(real_ok, ours.success(), "{name}: `{args:?}` ended differently: {}", ours.error());
    }
    let (real, ours) = (state(&a), state(&b));
    assert_eq!(real, ours, "{name}: the repositories differ");
}

fn nothing(_: &Path) {}

fn dirty(dir: &Path) {
    write(dir, "a.txt", "mod\n");
    write(dir, "b.txt", "staged\n");
    must(dir, &["add", "b.txt"], 0);
    write(dir, "u.txt", "untracked\n");
}

fn diverged(dir: &Path) {
    let mut tick = 50;
    commit_file(dir, "b.txt", "main-b", "mainb", &mut tick);
}

#[test]
fn history_forms_match_git() {
    if !has_git() {
        return;
    }
    scenario("cherry-pick", &nothing, &[&["cherry-pick", "feat~1"]]);
    scenario("cherry-pick -n", &nothing, &[&["cherry-pick", "--no-commit", "feat"]]);
    scenario("cherry-pick abort", &diverged, &[&["cherry-pick", "feat"], &["cherry-pick", "--abort"]]);
    scenario("cherry-pick conflict", &diverged, &[&["cherry-pick", "feat"]]);
    scenario("revert", &nothing, &[&["revert", "--no-edit", "HEAD"]]);
    scenario("merge --no-ff", &nothing, &[&["merge", "--no-ff", "-m", "merge feat", "feat"]]);
    scenario("merge --no-commit", &nothing, &[&["merge", "--no-commit", "--no-ff", "feat"]]);
    scenario("merge abort", &diverged, &[&["merge", "feat"], &["merge", "--abort"]]);
    scenario("rebase", &diverged, &[&["checkout", "-q", "feat"], &["rebase", "main"]]);
    scenario(
        "rebase continue",
        &diverged,
        &[
            &["checkout", "-q", "feat"],
            &["rebase", "main"],
            &["checkout", "--theirs", "--", "b.txt"],
            &["add", "b.txt"],
            &["rebase", "--continue"],
        ],
    );
    scenario("rebase abort", &diverged, &[&["checkout", "-q", "feat"], &["rebase", "main"], &["rebase", "--abort"]]);
    scenario("reset soft", &nothing, &[&["reset", "--soft", "HEAD~1"]]);
    scenario("reset hard", &nothing, &[&["reset", "--hard", "HEAD~2"]]);
    scenario("reset keep", &|d| write(d, "b.txt", "dirty\n"), &[&["reset", "--keep", "HEAD~1"]]);
    scenario("switch -c start", &nothing, &[&["switch", "-c", "nb", "HEAD~1"]]);
    scenario("switch --detach", &nothing, &[&["switch", "--detach", "HEAD~1"]]);
    scenario("branch -m", &nothing, &[&["branch", "-m", "feat", "renamed"]]);
    scenario("branch -m current", &nothing, &[&["branch", "-m", "main", "trunk"]]);
    scenario("branch -D", &nothing, &[&["branch", "-D", "feat"]]);
    scenario("checkout rev path", &nothing, &[&["checkout", "feat", "--", "c.txt"]]);
    scenario("checkout ours", &diverged, &[&["merge", "feat"], &["checkout", "--ours", "--", "b.txt"]]);
    scenario(
        "restore staged",
        &|d| {
            write(d, "a.txt", "x\n");
            must(d, &["add", "a.txt"], 0);
        },
        &[&["restore", "--staged", "--", "a.txt"]],
    );
    scenario("restore worktree", &|d| write(d, "a.txt", "x\n"), &[&["restore", "--", "a.txt"]]);
    scenario("add --", &|d| write(d, "n.txt", "new\n"), &[&["add", "--", "n.txt"]]);
    scenario(
        "commit --amend --no-edit",
        &|d| {
            write(d, "a.txt", "x\n");
            must(d, &["add", "a.txt"], 0);
        },
        &[&["commit", "--amend", "--no-edit"]],
    );
    scenario("-c override", &nothing, &[&["-c", "user.name=zed", "commit", "--allow-empty", "-m", "empty"]]);
}

#[test]
fn stash_forms_match_git() {
    if !has_git() {
        return;
    }
    scenario("stash push", &dirty, &[&["stash", "push", "-m", "wip"]]);
    scenario("stash -u", &dirty, &[&["stash", "push", "--include-untracked", "-m", "wip"]]);
    scenario("stash --keep-index", &dirty, &[&["stash", "push", "--keep-index", "-m", "wip"]]);
    scenario("stash paths", &dirty, &[&["stash", "push", "-m", "wip", "--", "a.txt"]]);
    scenario("stash pop", &dirty, &[&["stash", "push", "-m", "wip"], &["stash", "pop"]]);
    scenario("stash pop --index", &dirty, &[&["stash", "push", "-m", "wip"], &["stash", "pop", "--index"]]);
    scenario("stash apply -u", &dirty, &[&["stash", "push", "-u", "-m", "wip"], &["stash", "apply"]]);
    scenario(
        "stash drop",
        &dirty,
        &[&["stash", "push", "-m", "wip"], &["stash", "list"], &["stash", "drop", "stash@{0}"]],
    );
    scenario("stash branch", &dirty, &[&["stash", "push", "-m", "wip"], &["stash", "branch", "sb", "stash@{0}"]]);
}
