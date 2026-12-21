//! A repository: finding it from a folder inside (following `.git` files of worktrees and submodules), creating one,
//! and the reads everything else is built on: commits, trees, the index, the identity to sign with.

use crate::config::Config;
use crate::ignore::Ignore;
use crate::index::Index;
use crate::object::{self, Commit, Kind, Signature, TreeEntry, mode};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::Refs;
use crate::worktree::{Crlf, Options};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub struct Repository {
    /// This worktree's git folder (`.git`, or `.git/worktrees/<name>` for a linked worktree).
    pub git_dir: PathBuf,
    /// The folder shared by all worktrees.
    pub common_dir: PathBuf,
    /// The work tree; `None` for a bare repository.
    pub workdir: Option<PathBuf>,
    pub odb: Odb,
    pub refs: Refs,
    pub config: Config,
}

/// A flattened tree: every file's path with its mode and blob.
pub type Flat = BTreeMap<Vec<u8>, (u32, Oid)>;

impl Repository {
    /// Finds the repository that holds `start`, looking in its folders up to the root.
    pub fn discover(start: &Path) -> Result<Self> {
        let start = std::fs::canonicalize(start).with_context(|| format!("{} does not exist", start.display()))?;
        let mut dir = Some(start.as_path());
        while let Some(current) = dir {
            let dot = current.join(".git");
            if dot.is_dir() && dot.join("HEAD").exists() {
                return Self::open(&dot, Some(current));
            }
            if dot.is_file() {
                let text = std::fs::read_to_string(&dot)?;
                let target =
                    text.trim().strip_prefix("gitdir:").context("a .git file does not point to a git folder")?.trim();
                let target = if Path::new(target).is_absolute() { PathBuf::from(target) } else { current.join(target) };
                return Self::open(&target, Some(current));
            }
            // A bare repository opened from inside its own folder.
            if current.join("HEAD").is_file() && current.join("objects").is_dir() && current.join("refs").is_dir() {
                return Self::open(current, None);
            }
            dir = current.parent();
        }
        bail!("{} is not inside a git repository", start.display())
    }

    pub fn open(git_dir: &Path, workdir: Option<&Path>) -> Result<Self> {
        let git_dir =
            std::fs::canonicalize(git_dir).with_context(|| format!("{} does not exist", git_dir.display()))?;
        ensure!(git_dir.join("HEAD").exists(), "{} is not a git folder", git_dir.display());
        let common_dir = match std::fs::read_to_string(git_dir.join("commondir")) {
            Ok(text) => {
                let target = PathBuf::from(text.trim());
                std::fs::canonicalize(if target.is_absolute() { target } else { git_dir.join(target) })?
            }
            Err(_) => git_dir.clone(),
        };
        let config = Config::load(Some(&common_dir));
        let format = config.get("extensions.objectformat").unwrap_or("sha1").to_ascii_lowercase();
        ensure!(format == "sha1", "repositories with {format} object names are not supported yet");
        let workdir = match workdir {
            Some(dir) if !config.get_bool("core.bare").unwrap_or(false) => Some(dir.to_path_buf()),
            _ => None,
        };
        let odb = Odb::open(&common_dir.join("objects"))?;
        let refs = Refs { git_dir: git_dir.clone(), common_dir: common_dir.clone() };
        Ok(Self { git_dir, common_dir, workdir, odb, refs, config })
    }

    /// Makes a new repository in `path` (bare: `path` is the git folder itself).
    pub fn init(path: &Path, bare: bool, branch: &str) -> Result<Self> {
        crate::refs::check_name(&format!("refs/heads/{branch}"))?;
        std::fs::create_dir_all(path)?;
        let git_dir = if bare { path.to_path_buf() } else { path.join(".git") };
        if git_dir.join("HEAD").exists() {
            return Self::open(&git_dir, (!bare).then_some(path));
        }
        for folder in ["objects/info", "objects/pack", "refs/heads", "refs/tags", "info", "hooks"] {
            std::fs::create_dir_all(git_dir.join(folder))?;
        }
        std::fs::write(git_dir.join("HEAD"), format!("ref: refs/heads/{branch}\n"))?;
        let filemode = if cfg!(unix) { "true" } else { "false" };
        let mut config = format!("[core]\n\trepositoryformatversion = 0\n\tfilemode = {filemode}\n\tbare = {bare}\n");
        if !bare {
            config.push_str("\tlogallrefupdates = true\n");
        }
        if cfg!(windows) {
            config.push_str("\tsymlinks = false\n\tignorecase = true\n");
        }
        std::fs::write(git_dir.join("config"), config)?;
        std::fs::write(
            git_dir.join("description"),
            "Unnamed repository; edit this file 'description' to name the repository.\n",
        )?;
        std::fs::write(
            git_dir.join("info").join("exclude"),
            "# git ls-files --others --exclude-from=.git/info/exclude\n",
        )?;
        Self::open(&git_dir, (!bare).then_some(path))
    }

    pub fn reload_config(&mut self) {
        self.config = Config::load(Some(&self.common_dir));
    }

    pub fn workdir(&self) -> Result<&Path> {
        self.workdir.as_deref().context("this is a bare repository; it has no work tree")
    }

    pub fn index_path(&self) -> PathBuf {
        self.git_dir.join("index")
    }

    pub fn index(&self) -> Result<Index> {
        Index::read(&self.index_path())
    }

    pub fn options(&self) -> Options {
        let autocrlf = match self.config.get("core.autocrlf").map(|v| v.to_ascii_lowercase()) {
            Some(v) if v == "input" => Crlf::Input,
            Some(v) if matches!(v.as_str(), "true" | "yes" | "on" | "1") => Crlf::True,
            _ => Crlf::False,
        };
        Options {
            filemode: self.config.get_bool("core.filemode").unwrap_or(cfg!(unix)),
            symlinks: self.config.get_bool("core.symlinks").unwrap_or(cfg!(unix)),
            autocrlf,
        }
    }

    /// The ignore rules that hold everywhere; folders add their own `.gitignore` as a walk reaches them.
    pub fn ignore(&self) -> Ignore {
        let excludes =
            self.config.get("core.excludesfile").map(|p| match (p.strip_prefix("~/"), crate::config::home()) {
                (Some(rest), Some(home)) => home.join(rest),
                _ => PathBuf::from(p),
            });
        let default = crate::config::home().map(|h| {
            std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| h.join(".config"))
                .join("git")
                .join("ignore")
        });
        Ignore::new(&self.common_dir, excludes.or(default).as_deref())
    }

    /// The commit `HEAD` points at; `None` on a branch with no commits yet.
    pub fn head(&self) -> Result<Option<Oid>> {
        self.refs.resolve("HEAD")
    }

    /// The short name of the current branch (`main`), or `None` when `HEAD` is detached.
    pub fn branch(&self) -> Result<Option<String>> {
        Ok(self.refs.head_branch()?.map(|r| r.strip_prefix("refs/heads/").unwrap_or(&r).to_string()))
    }

    pub fn commit(&self, oid: &Oid) -> Result<Commit> {
        let object = self.odb.read(oid)?;
        match object.kind {
            Kind::Commit => Commit::parse(&object.data),
            Kind::Tag => {
                let tag = object::Tag::parse(&object.data)?;
                self.commit(&tag.object)
            }
            other => bail!("{oid} is a {}, not a commit", other.name()),
        }
    }

    /// Follows tags to the object they name.
    pub fn peel(&self, oid: &Oid) -> Result<(Kind, Oid)> {
        let mut current = *oid;
        for _ in 0..16 {
            let object = self.odb.read(&current)?;
            if object.kind != Kind::Tag {
                return Ok((object.kind, current));
            }
            current = object::Tag::parse(&object.data)?.object;
        }
        bail!("{oid} is a chain of tags that does not end")
    }

    /// The tree of a commit (or a tree name given directly).
    pub fn tree_of(&self, oid: &Oid) -> Result<Oid> {
        let (kind, target) = self.peel(oid)?;
        match kind {
            Kind::Commit => Ok(self.commit(&target)?.tree),
            Kind::Tree => Ok(target),
            other => bail!("{oid} is a {}, which has no tree", other.name()),
        }
    }

    pub fn tree(&self, oid: &Oid) -> Result<Vec<TreeEntry>> {
        object::parse_tree(&self.odb.read_kind(oid, Kind::Tree)?)
    }

    /// Every file in a tree with its full path.
    pub fn flatten(&self, tree: &Oid) -> Result<Flat> {
        let mut out = BTreeMap::new();
        self.flatten_into(tree, &mut Vec::new(), &mut out)?;
        Ok(out)
    }

    fn flatten_into(&self, tree: &Oid, prefix: &mut Vec<u8>, out: &mut Flat) -> Result<()> {
        for entry in self.tree(tree)? {
            let len = prefix.len();
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            prefix.extend_from_slice(&entry.name);
            if entry.is_tree() {
                self.flatten_into(&entry.oid, prefix, out)?;
            } else {
                out.insert(prefix.clone(), (entry.mode, entry.oid));
            }
            prefix.truncate(len);
        }
        Ok(())
    }

    /// The flattened tree of `HEAD`, empty before the first commit.
    pub fn head_flat(&self) -> Result<Flat> {
        match self.head()? {
            Some(oid) => self.flatten(&self.commit(&oid)?.tree),
            None => Ok(BTreeMap::new()),
        }
    }

    /// The entry at `path` (a file or folder) inside a tree.
    pub fn entry_at(&self, tree: &Oid, path: &[u8]) -> Result<Option<(u32, Oid)>> {
        if path.is_empty() {
            return Ok(Some((mode::TREE, *tree)));
        }
        let mut current = *tree;
        let parts: Vec<&[u8]> = path.split(|b| *b == b'/').filter(|p| !p.is_empty()).collect();
        for (i, part) in parts.iter().enumerate() {
            let entries = self.tree(&current)?;
            let Some(entry) = entries.into_iter().find(|e| e.name == *part) else { return Ok(None) };
            if i + 1 == parts.len() {
                return Ok(Some((entry.mode, entry.oid)));
            }
            if !entry.is_tree() {
                return Ok(None);
            }
            current = entry.oid;
        }
        Ok(None)
    }

    /// Writes the trees for the stage-0 entries of an index and returns the root tree's name.
    pub fn write_tree(&self, index: &Index) -> Result<Oid> {
        ensure!(!index.has_conflicts(), "there are unresolved conflicts; resolve them and stage the files first");
        let entries: Vec<(&[u8], u32, Oid)> = index
            .entries
            .iter()
            .filter(|e| e.extended & crate::index::INTENT_TO_ADD == 0)
            .map(|e| (e.path.as_slice(), e.mode, e.oid))
            .collect();
        self.write_tree_from(&entries)
    }

    /// Writes trees for sorted `(path, mode, blob)` triples.
    pub fn write_tree_from(&self, entries: &[(&[u8], u32, Oid)]) -> Result<Oid> {
        self.build(entries, 0)
    }

    fn build(&self, entries: &[(&[u8], u32, Oid)], depth: usize) -> Result<Oid> {
        let mut out: Vec<TreeEntry> = Vec::new();
        let mut i = 0;
        while i < entries.len() {
            let (path, mode, oid) = entries[i];
            let rest = &path[depth..];
            match rest.iter().position(|b| *b == b'/') {
                None => {
                    out.push(TreeEntry { mode, name: rest.to_vec(), oid });
                    i += 1;
                }
                Some(slash) => {
                    let name = &rest[..slash];
                    let mut j = i;
                    while j < entries.len()
                        && entries[j].0.len() > depth + slash
                        && &entries[j].0[depth..depth + slash] == name
                        && entries[j].0[depth + slash] == b'/'
                    {
                        j += 1;
                    }
                    let sub = self.build(&entries[i..j], depth + slash + 1)?;
                    out.push(TreeEntry { mode: mode::TREE, name: name.to_vec(), oid: sub });
                    i = j;
                }
            }
        }
        let data = object::write_tree(&mut out);
        self.odb.write(Kind::Tree, &data)
    }

    /// The identity commits are made as: `user.name` and `user.email`, or the `GIT_*` variables, which win.
    pub fn signature(&self, role: &str) -> Result<Signature> {
        let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let upper = role.to_ascii_uppercase();
        let name = env(&format!("GIT_{upper}_NAME")).or_else(|| self.config.get("user.name").map(str::to_string));
        let email = env(&format!("GIT_{upper}_EMAIL"))
            .or_else(|| self.config.get("user.email").map(str::to_string))
            .or_else(|| env("EMAIL"));
        let (Some(name), Some(email)) = (name, email) else {
            bail!(
                "tell git who you are: set user.name and user.email (git config user.name \"Your Name\"; git config user.email you@example.com)"
            );
        };
        let mut signature = Signature::now(name.trim(), email.trim());
        if let Some(date) = env(&format!("GIT_{upper}_DATE")) {
            // `@<seconds> <offset>` and `<seconds> <offset>` are the forms scripts use.
            let mut parts = date.trim_start_matches('@').split_whitespace();
            if let Some(time) = parts.next().and_then(|t| t.parse().ok()) {
                signature.time = time;
                if let Some(offset) = parts.next() {
                    signature.offset = Signature::parse(&format!("x <x> 0 {offset}")).map(|s| s.offset).unwrap_or(0);
                }
            }
        }
        Ok(signature)
    }

    /// The upstream of a branch as a remote-tracking ref (`refs/remotes/origin/main`), from `branch.<name>.*`.
    pub fn upstream(&self, branch: &str) -> Option<String> {
        let remote = self.config.get(&format!("branch.{branch}.remote"))?;
        let merge = self.config.get(&format!("branch.{branch}.merge"))?;
        let short = merge.strip_prefix("refs/heads/").unwrap_or(merge);
        if remote == "." {
            return Some(format!("refs/heads/{short}"));
        }
        Some(format!("refs/remotes/{remote}/{short}"))
    }

    /// True when the folder holds a merge in progress.
    pub fn merging(&self) -> Option<Oid> {
        std::fs::read_to_string(self.git_dir.join("MERGE_HEAD"))
            .ok()
            .and_then(|t| Oid::from_hex(t.lines().next()?).ok())
    }
}
