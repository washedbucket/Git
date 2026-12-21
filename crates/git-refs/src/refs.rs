//! References: `HEAD`, branches, tags and remote branches, as loose files under `refs/` and lines in `packed-refs`.
//! Updates take a `.lock` file first and check the old value, as git does, so two writers cannot lose each other's
//! change, and each update is written to the reflog.

use crate::object::Signature;
use crate::oid::Oid;
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Direct(Oid),
    Symbolic(String),
}

pub struct Refs {
    /// The folder of this worktree (`HEAD` lives here).
    pub git_dir: PathBuf,
    /// The folder shared by all worktrees (`refs/`, `packed-refs`).
    pub common_dir: PathBuf,
}

/// Checks a reference name the way `git check-ref-format` does.
pub fn check_name(name: &str) -> Result<()> {
    let bad = name.is_empty()
        || name.len() > 1024
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.ends_with(".lock")
        || name.contains("..")
        || name.contains("@{")
        || name.contains("//")
        || name == "@"
        || name.split('/').any(|part| part.starts_with('.') || part.is_empty())
        || name
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || matches!(b, b' ' | b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\'));
    ensure!(!bad, "{name} is not a valid reference name");
    Ok(())
}

impl Refs {
    fn base_for(&self, name: &str) -> &Path {
        if name == "HEAD"
            || name.starts_with("refs/bisect/")
            || name.starts_with("refs/worktree/")
            || !name.starts_with("refs/")
        {
            &self.git_dir
        } else {
            &self.common_dir
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.base_for(name).join(name)
    }

    pub fn packed(&self) -> Result<BTreeMap<String, Oid>> {
        let text = match std::fs::read_to_string(self.common_dir.join("packed-refs")) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(e.into()),
        };
        let mut out = BTreeMap::new();
        for line in text.lines() {
            if line.starts_with('#') || line.starts_with('^') || line.len() < 42 {
                continue;
            }
            if let Ok(oid) = Oid::from_hex(&line[..40]) {
                out.insert(line[41..].to_string(), oid);
            }
        }
        Ok(out)
    }

    /// The value stored for `name`, not followed.
    pub fn read(&self, name: &str) -> Result<Option<Value>> {
        match std::fs::read_to_string(self.path(name)) {
            Ok(text) => {
                let text = text.trim();
                if let Some(target) = text.strip_prefix("ref:") {
                    return Ok(Some(Value::Symbolic(target.trim().to_string())));
                }
                Ok(Some(Value::Direct(
                    Oid::from_hex(text).with_context(|| format!("the reference {name} is damaged"))?,
                )))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.kind() == std::io::ErrorKind::IsADirectory => {
                Ok(self.packed()?.get(name).map(|o| Value::Direct(*o)))
            }
            Err(e) => {
                // A folder where a file was expected (refs/heads/a when refs/heads/a/b exists) means no such ref.
                if self.path(name).is_dir() {
                    return Ok(self.packed()?.get(name).map(|o| Value::Direct(*o)));
                }
                Err(e.into())
            }
        }
    }

    /// Follows symbolic references to an object name; `None` for an unborn branch or a missing ref.
    pub fn resolve(&self, name: &str) -> Result<Option<Oid>> {
        let mut current = name.to_string();
        for _ in 0..8 {
            match self.read(&current)? {
                None => return Ok(None),
                Some(Value::Direct(oid)) => return Ok(Some(oid)),
                Some(Value::Symbolic(target)) => current = target,
            }
        }
        bail!("the reference {name} points in a circle")
    }

    /// The branch `HEAD` points at (`refs/heads/...`), or `None` when it is detached.
    pub fn head_branch(&self) -> Result<Option<String>> {
        match self.read("HEAD")? {
            Some(Value::Symbolic(target)) => Ok(Some(target)),
            _ => Ok(None),
        }
    }

    /// All references under `prefix` (such as `refs/heads/`), loose ones over packed ones, sorted by name.
    pub fn list(&self, prefix: &str) -> Result<Vec<(String, Oid)>> {
        let mut out = self.packed()?;
        out.retain(|name, _| name.starts_with(prefix));
        let mut stack = vec![self.common_dir.join("refs")];
        while let Some(folder) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&folder) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(path);
                    continue;
                }
                let Ok(relative) = path.strip_prefix(&self.common_dir) else { continue };
                let name = relative.to_string_lossy().replace('\\', "/");
                if !name.starts_with(prefix) || name.ends_with(".lock") {
                    continue;
                }
                if let Ok(Some(oid)) = self.resolve(&name) {
                    out.insert(name, oid);
                }
            }
        }
        Ok(out.into_iter().collect())
    }

    /// Sets `name` to `new`. With `expected`, fails unless the current value is that (`Some(None)` means "must not
    /// exist"). The reflog gets `message`.
    pub fn update(
        &self,
        name: &str,
        new: Oid,
        expected: Option<Option<Oid>>,
        who: &Signature,
        message: &str,
    ) -> Result<()> {
        // Through a symbolic HEAD the branch it names is what changes, and both reflogs record it.
        let target =
            if name == "HEAD" { self.head_branch()?.unwrap_or_else(|| "HEAD".to_string()) } else { name.to_string() };
        if target != "HEAD" {
            check_name(&target)?;
        }
        let path = self.path(&target);
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder).with_context(|| format!("could not make room for {target}"))?;
        }
        let lock = Lock::take(&path)?;
        let old = self.resolve(&target)?;
        if let Some(expected) = expected {
            ensure!(
                old == expected,
                "{target} changed while it was being updated (it is {} now)",
                old.map(|o| o.short(10)).unwrap_or_else(|| "missing".into())
            );
        }
        lock.commit(format!("{new}\n").as_bytes())?;
        let old = old.unwrap_or(Oid::ZERO);
        self.log(&target, old, new, who, message);
        if name == "HEAD" && target != "HEAD" {
            self.log("HEAD", old, new, who, message);
        }
        Ok(())
    }

    /// Points `name` (usually `HEAD`) at another reference.
    pub fn set_symbolic(&self, name: &str, target: &str) -> Result<()> {
        check_name(target)?;
        let path = self.path(name);
        let lock = Lock::take(&path)?;
        lock.commit(format!("ref: {target}\n").as_bytes())
    }

    /// Points `HEAD` at a commit directly (detached).
    pub fn detach(&self, oid: Oid, who: &Signature, message: &str) -> Result<()> {
        let old = self.resolve("HEAD")?.unwrap_or(Oid::ZERO);
        let lock = Lock::take(&self.path("HEAD"))?;
        lock.commit(format!("{oid}\n").as_bytes())?;
        self.log("HEAD", old, oid, who, message);
        Ok(())
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        check_name(name)?;
        let path = self.path(name);
        let packed = self.packed()?;
        ensure!(path.is_file() || packed.contains_key(name), "{name} does not exist");
        if packed.contains_key(name) {
            let file = self.common_dir.join("packed-refs");
            let lock = Lock::take(&file)?;
            let text = std::fs::read_to_string(&file)?;
            let mut out = String::new();
            let mut skip_peeled = false;
            for line in text.lines() {
                if line.starts_with('^') && skip_peeled {
                    continue;
                }
                skip_peeled = line.len() > 41 && &line[41..] == name;
                if !skip_peeled {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            lock.commit(out.as_bytes())?;
        }
        if path.is_file() {
            std::fs::remove_file(&path)?;
        }
        let _ = std::fs::remove_file(self.base_for(name).join("logs").join(name));
        // Leave no empty folders behind under refs/.
        let mut folder = path.parent().map(Path::to_path_buf);
        while let Some(dir) = folder {
            if dir.ends_with("refs") || std::fs::remove_dir(&dir).is_err() {
                break;
            }
            folder = dir.parent().map(Path::to_path_buf);
        }
        Ok(())
    }

    /// Appends a line to the reflog of `name`.
    pub fn log(&self, name: &str, old: Oid, new: Oid, who: &Signature, message: &str) {
        let path = self.base_for(name).join("logs").join(name);
        if let Some(folder) = path.parent() {
            let _ = std::fs::create_dir_all(folder);
        }
        let line = format!("{old} {new} {}\t{}\n", who.format(), message.lines().next().unwrap_or(""));
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(line.as_bytes());
        }
    }

    /// The reflog of `name`, newest first: (old, new, seconds since 1970, message).
    pub fn reflog_full(&self, name: &str) -> Vec<(Oid, Oid, i64, String)> {
        let path = self.base_for(name).join("logs").join(name);
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let mut out: Vec<(Oid, Oid, i64, String)> = text
            .lines()
            .filter_map(|line| {
                let old = Oid::from_hex(line.get(..40)?).ok()?;
                let new = Oid::from_hex(line.get(41..81)?).ok()?;
                let (who, message) = line.split_once('\t').unwrap_or((line, ""));
                let mut tail = who.rsplit(' ');
                let _zone = tail.next();
                let time = tail.next().and_then(|t| t.parse().ok()).unwrap_or(0);
                Some((old, new, time, message.to_string()))
            })
            .collect();
        out.reverse();
        out
    }

    /// The reflog of `name`, newest first: (old, new, message).
    pub fn reflog(&self, name: &str) -> Vec<(Oid, Oid, String)> {
        let path = self.base_for(name).join("logs").join(name);
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let mut out: Vec<(Oid, Oid, String)> = text
            .lines()
            .filter_map(|line| {
                let old = Oid::from_hex(line.get(..40)?).ok()?;
                let new = Oid::from_hex(line.get(41..81)?).ok()?;
                let message = line.split_once('\t').map(|(_, m)| m.to_string()).unwrap_or_default();
                Some((old, new, message))
            })
            .collect();
        out.reverse();
        out
    }
}

/// A `.lock` file next to the file it guards: created exclusively, renamed over the file to commit, removed if
/// dropped without committing.
pub struct Lock {
    target: PathBuf,
    lock: PathBuf,
    done: bool,
}

impl Lock {
    pub fn take(target: &Path) -> Result<Self> {
        let lock = PathBuf::from(format!("{}.lock", target.display()));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock) {
            Ok(_) => Ok(Self { target: target.to_path_buf(), lock, done: false }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => bail!(
                "{} is locked by another git process; if none is running, delete {}",
                target.display(),
                lock.display()
            ),
            Err(e) => Err(anyhow::Error::new(e).context(format!("could not lock {}", target.display()))),
        }
    }

    pub fn commit(mut self, content: &[u8]) -> Result<()> {
        std::fs::write(&self.lock, content)?;
        std::fs::rename(&self.lock, &self.target)
            .with_context(|| format!("could not update {}", self.target.display()))?;
        self.done = true;
        Ok(())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_file(&self.lock);
        }
    }
}
