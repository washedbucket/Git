//! The work tree: reading files the way git stores them (symbolic links as their target, the executable bit, line
//! ends under `core.autocrlf`), writing them back on checkout, and walking the folders for files git does not track
//! yet, skipping ignored folders without opening them.

use crate::ignore::Ignore;
use crate::index::Index;
use crate::object::mode;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// How files are turned into blobs and back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// `core.filemode`: whether the executable bit is trusted.
    pub filemode: bool,
    /// `core.symlinks`: whether links are made as links (otherwise as small files holding the target).
    pub symlinks: bool,
    pub autocrlf: Crlf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Crlf {
    /// Store and check out as is.
    False,
    /// CRLF to LF when storing, LF to CRLF on checkout.
    True,
    /// CRLF to LF when storing only.
    Input,
}

impl Default for Options {
    fn default() -> Self {
        Self { filemode: cfg!(unix), symlinks: cfg!(unix), autocrlf: Crlf::False }
    }
}

/// True when the data looks like text (no NUL in the first 8000 bytes), as git decides.
pub fn is_text(data: &[u8]) -> bool {
    !data[..data.len().min(8000)].contains(&0)
}

pub fn path_of(root: &Path, relative: &[u8]) -> PathBuf {
    let text = String::from_utf8_lossy(relative);
    let mut out = root.to_path_buf();
    for part in text.split('/') {
        out.push(part);
    }
    out
}

/// The mode git records for a file on disk; `old` is the index's mode, kept where the file system cannot tell.
pub fn mode_of(meta: &std::fs::Metadata, old: Option<u32>, options: &Options) -> u32 {
    if meta.file_type().is_symlink() {
        return mode::SYMLINK;
    }
    if meta.is_dir() {
        return mode::GITLINK;
    }
    if !options.filemode {
        return match old {
            Some(m) if mode::is_blob(m) && m != mode::SYMLINK => m,
            Some(mode::SYMLINK) if !options.symlinks => mode::SYMLINK,
            _ => mode::FILE,
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return mode::EXECUTABLE;
        }
    }
    mode::FILE
}

/// A file's content as git stores it.
pub fn read_blob(path: &Path, meta: &std::fs::Metadata, options: &Options) -> Result<Vec<u8>> {
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path).with_context(|| format!("could not read the link {}", path.display()))?;
        return Ok(target.to_string_lossy().replace('\\', "/").into_bytes());
    }
    let data = std::fs::read(path).with_context(|| format!("could not read {}", path.display()))?;
    Ok(match options.autocrlf {
        Crlf::True | Crlf::Input if is_text(&data) && data.windows(2).any(|w| w == b"\r\n") => crlf_to_lf(&data),
        _ => data,
    })
}

fn crlf_to_lf(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'\r' && data.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        out.push(data[i]);
        i += 1;
    }
    out
}

fn lf_to_crlf(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 32);
    for (i, b) in data.iter().enumerate() {
        if *b == b'\n' && (i == 0 || data[i - 1] != b'\r') {
            out.push(b'\r');
        }
        out.push(*b);
    }
    out
}

/// Writes a blob to the work tree, making folders as needed and replacing what was there.
pub fn write_file(
    root: &Path,
    relative: &[u8],
    file_mode: u32,
    data: &[u8],
    options: &Options,
) -> Result<std::fs::Metadata> {
    let path = path_of(root, relative);
    check_inside(root, relative)?;
    if let Some(folder) = path.parent() {
        // A file where a folder must go (or a link to elsewhere) is removed first.
        let mut walk = root.to_path_buf();
        let parts: Vec<&str> = std::str::from_utf8(relative).unwrap_or_default().split('/').collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            walk.push(part);
            if let Ok(meta) = std::fs::symlink_metadata(&walk)
                && !meta.is_dir()
            {
                std::fs::remove_file(&walk)?;
            }
        }
        std::fs::create_dir_all(folder).with_context(|| format!("could not make the folder {}", folder.display()))?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    if file_mode == mode::SYMLINK && options.symlinks {
        let target = String::from_utf8_lossy(data).to_string();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &path)
            .with_context(|| format!("could not make the link {}", path.display()))?;
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&target, &path)
            .with_context(|| format!("could not make the link {}", path.display()))?;
    } else {
        let content = if options.autocrlf == Crlf::True && file_mode != mode::SYMLINK && is_text(data) {
            lf_to_crlf(data)
        } else {
            data.to_vec()
        };
        std::fs::write(&path, content).with_context(|| format!("could not write {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let bits = if file_mode == mode::EXECUTABLE { 0o755 } else { 0o644 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(bits))?;
        }
    }
    Ok(std::fs::symlink_metadata(&path)?)
}

/// Removes a file from the work tree and any folders it leaves empty.
pub fn remove_file(root: &Path, relative: &[u8]) -> Result<()> {
    check_inside(root, relative)?;
    let path = path_of(root, relative);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => std::fs::remove_file(&path).with_context(|| format!("could not remove {}", path.display()))?,
        Err(_) => {}
    }
    let mut folder = path.parent().map(Path::to_path_buf);
    while let Some(dir) = folder {
        if dir == root || std::fs::remove_dir(&dir).is_err() {
            break;
        }
        folder = dir.parent().map(Path::to_path_buf);
    }
    Ok(())
}

/// Refuses paths that would leave the work tree or touch a `.git` folder, whatever a tree from elsewhere says.
pub fn check_inside(_root: &Path, relative: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(relative).context("a path is not UTF-8")?;
    let bad = text.is_empty()
        || text.starts_with('/')
        || text.contains('\\')
        || text.contains('\0')
        || text.split('/').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || part.eq_ignore_ascii_case(".git")
                || (cfg!(windows) && part.contains(':'))
        });
    anyhow::ensure!(!bad, "the path {text} is not allowed in a work tree");
    Ok(())
}

/// A file found by the walk that the index does not track.
#[derive(Debug, Clone)]
pub struct Found {
    pub path: Vec<u8>,
    /// A folder holding another repository (shown as `path/`).
    pub nested_repo: bool,
}

/// Walks the work tree for untracked files: ignored ones are left out, ignored folders are not opened unless they
/// hold tracked files, and `.git` is skipped. `ignore` gets each folder's `.gitignore` on the way.
pub fn untracked(root: &Path, index: &Index, ignore: &mut Ignore) -> Result<Vec<Found>> {
    let mut out = Vec::new();
    walk(root, b"", index, ignore, &mut out)?;
    Ok(out)
}

fn walk(root: &Path, base: &[u8], index: &Index, ignore: &mut Ignore, out: &mut Vec<Found>) -> Result<()> {
    let folder = if base.is_empty() { root.to_path_buf() } else { path_of(root, base) };
    let mark = ignore.mark();
    ignore.add_folder(root, base);
    let mut entries: Vec<_> = match std::fs::read_dir(&folder) {
        Ok(entries) => entries.flatten().collect(),
        Err(_) => {
            ignore.reset(mark);
            return Ok(());
        }
    };
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == ".git" {
            // a submodule the index tracks
            continue;
        }
        let mut path = base.to_vec();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(name.as_bytes());
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            if index.contains(&path) {
                continue;
            }
            let tracked_inside = index.has_under(&path);
            if !tracked_inside && ignore.is_ignored(&path, true) {
                continue;
            }
            if !tracked_inside && entry.path().join(".git").exists() {
                out.push(Found { path, nested_repo: true });
                continue;
            }
            walk(root, &path, index, ignore, out)?;
        } else {
            if index.contains(&path) {
                continue;
            }
            if ignore.is_ignored(&path, false) {
                continue;
            }
            out.push(Found { path, nested_repo: false });
        }
    }
    ignore.reset(mark);
    Ok(())
}

/// Every non-ignored file under `base` (a folder relative to the root), tracked or not: what `git add <folder>` adds.
pub fn files_under(root: &Path, base: &[u8], ignore: &mut Ignore) -> Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    // The ignore files of the folders above apply too.
    let mut above = Vec::new();
    for part in std::str::from_utf8(base).unwrap_or_default().split('/').filter(|p| !p.is_empty()) {
        ignore.add_folder(root, &above);
        if !above.is_empty() {
            above.push(b'/');
        }
        above.extend_from_slice(part.as_bytes());
    }
    collect(root, base, ignore, &mut out)?;
    Ok(out)
}

fn collect(root: &Path, base: &[u8], ignore: &mut Ignore, out: &mut Vec<Vec<u8>>) -> Result<()> {
    let folder = if base.is_empty() { root.to_path_buf() } else { path_of(root, base) };
    let mark = ignore.mark();
    ignore.add_folder(root, base);
    let mut entries: Vec<_> = std::fs::read_dir(&folder).map(|e| e.flatten().collect()).unwrap_or_default();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == ".git" {
            continue;
        }
        let mut path = base.to_vec();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(name.as_bytes());
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            if !ignore.is_ignored(&path, true) && !entry.path().join(".git").exists() {
                collect(root, &path, ignore, out)?;
            }
        } else if !ignore.is_ignored(&path, false) {
            out.push(path);
        }
    }
    ignore.reset(mark);
    Ok(())
}
