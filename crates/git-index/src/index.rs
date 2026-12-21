//! The index (`.git/index`, the staging area): one entry per tracked file with its object name, mode and the file's
//! stat data from when it was last hashed, so a status can skip files that have not changed on disk. Versions 2, 3 and
//! 4 are read; version 2 is written (3 when an entry carries extended flags). Optional extensions are dropped on
//! write, as git rebuilds them; a split or sparse index is refused rather than damaged.

use crate::oid::Oid;
use crate::refs::Lock;
use anyhow::{Context, Result, bail, ensure};
use std::path::Path;

const EXTENDED: u16 = 0x4000;
pub const SKIP_WORKTREE: u16 = 0x4000;
pub const INTENT_TO_ADD: u16 = 0x2000;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Entry {
    pub ctime: (u32, u32),
    pub mtime: (u32, u32),
    pub dev: u32,
    pub ino: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
    pub oid: Oid,
    /// Assume-valid and the merge stage (0 normally; 1 base, 2 ours, 3 theirs during a conflict).
    pub flags: u16,
    /// Version 3 flags: skip-worktree and intent-to-add.
    pub extended: u16,
    pub path: Vec<u8>,
}

impl Entry {
    pub fn stage(&self) -> u8 {
        ((self.flags >> 12) & 3) as u8
    }

    pub fn path_str(&self) -> String {
        String::from_utf8_lossy(&self.path).into_owned()
    }

    pub fn set_stage(&mut self, stage: u8) {
        self.flags = (self.flags & !0x3000) | (((stage & 3) as u16) << 12);
    }

    /// Fills in the stat data from a file's metadata.
    pub fn set_stat(&mut self, meta: &std::fs::Metadata) {
        let stat = Stat::of(meta);
        self.ctime = stat.ctime;
        self.mtime = stat.mtime;
        self.dev = stat.dev;
        self.ino = stat.ino;
        self.uid = stat.uid;
        self.gid = stat.gid;
        self.size = stat.size;
    }

    /// True when the file on disk still has the stat data recorded here (so it need not be hashed again).
    pub fn stat_matches(&self, meta: &std::fs::Metadata) -> bool {
        let stat = Stat::of(meta);
        // ctime, uid and gid change for reasons that do not touch content (and differ on some file systems), so like
        // git with core.trustctime off they are not compared; inode and device are only compared when both are known.
        self.mtime == stat.mtime
            && self.size == stat.size
            && (self.ino == 0 || stat.ino == 0 || self.ino == stat.ino)
            && (self.dev == 0 || stat.dev == 0 || self.dev == stat.dev)
    }
}

pub struct Stat {
    pub ctime: (u32, u32),
    pub mtime: (u32, u32),
    pub dev: u32,
    pub ino: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
}

impl Stat {
    pub fn of(meta: &std::fs::Metadata) -> Self {
        let split = |t: std::io::Result<std::time::SystemTime>| {
            t.ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or((0, 0), |d| (d.as_secs() as u32, d.subsec_nanos()))
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                ctime: (meta.ctime() as u32, meta.ctime_nsec() as u32),
                mtime: split(meta.modified()),
                dev: meta.dev() as u32,
                ino: meta.ino() as u32,
                uid: meta.uid(),
                gid: meta.gid(),
                size: meta.len() as u32,
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                ctime: split(meta.created()),
                mtime: split(meta.modified()),
                dev: 0,
                ino: 0,
                uid: 0,
                gid: 0,
                size: meta.len() as u32,
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Index {
    /// Sorted by path, then stage.
    pub entries: Vec<Entry>,
    /// When the file was last written: entries changed in that same moment must be hashed again ("racy git").
    pub written: (u32, u32),
}

fn compare(a: &Entry, b: &Entry) -> std::cmp::Ordering {
    a.path.cmp(&b.path).then(a.stage().cmp(&b.stage()))
}

impl Index {
    pub fn read(path: &Path) -> Result<Self> {
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(anyhow::Error::new(e).context("could not read the index")),
        };
        let written = std::fs::metadata(path).map(|m| Stat::of(&m).mtime).unwrap_or_default();
        let mut index = Self::parse(&data)?;
        index.written = written;
        Ok(index)
    }

    pub fn parse(data: &[u8]) -> Result<Self> {
        ensure!(data.len() >= 32 && &data[..4] == b"DIRC", "the index is not a git index");
        let body = data.len() - 20;
        let sum: [u8; 20] = extras::digest::sha1(&data[..body]);
        ensure!(sum == data[body..], "the index is damaged (its checksum does not match)");
        let version = be32(data, 4);
        ensure!((2..=4).contains(&version), "index version {version} is not supported");
        let count = be32(data, 8) as usize;
        let mut at = 12;
        let mut entries = Vec::with_capacity(count);
        let mut previous: Vec<u8> = Vec::new();
        for _ in 0..count {
            ensure!(at + 62 <= body, "the index is cut short");
            let start = at;
            let word = |i: usize| be32(data, start + i * 4);
            let mut entry = Entry {
                ctime: (word(0), word(1)),
                mtime: (word(2), word(3)),
                dev: word(4),
                ino: word(5),
                mode: word(6),
                uid: word(7),
                gid: word(8),
                size: word(9),
                oid: Oid::from_bytes(&data[start + 40..start + 60])?,
                flags: u16::from_be_bytes([data[start + 60], data[start + 61]]),
                extended: 0,
                path: Vec::new(),
            };
            at = start + 62;
            let raw_flags = entry.flags;
            // Only assume-valid and the stage are kept; the name length and the extended bit are worked out on write.
            entry.flags &= 0xb000;
            if raw_flags & EXTENDED != 0 {
                ensure!(version >= 3, "an index entry uses version 3 flags in a version 2 index");
                entry.extended = u16::from_be_bytes([data[at], data[at + 1]]);
                at += 2;
            }
            if version == 4 {
                let mut c = data[at];
                at += 1;
                let mut strip = (c & 0x7f) as usize;
                while c & 0x80 != 0 {
                    c = data[at];
                    at += 1;
                    strip = ((strip + 1) << 7) | (c & 0x7f) as usize;
                }
                ensure!(strip <= previous.len(), "an index path is malformed");
                let nul = data[at..body].iter().position(|b| *b == 0).context("an index path has no end")?;
                let mut path = previous[..previous.len() - strip].to_vec();
                path.extend_from_slice(&data[at..at + nul]);
                at += nul + 1;
                entry.path = path;
            } else {
                let nul = data[at..body].iter().position(|b| *b == 0).context("an index path has no end")?;
                entry.path = data[at..at + nul].to_vec();
                // Entries are padded with NULs to a multiple of 8 bytes.
                let length = at + nul - start;
                at = start + (length + 8) / 8 * 8;
            }
            previous = entry.path.clone();
            entries.push(entry);
        }
        // Extensions: the optional ones (an upper-case first letter) are skipped; the others change what the entries
        // mean, so an index that has them is not something this can change safely.
        while at + 8 <= body {
            let signature = &data[at..at + 4];
            let size = be32(data, at + 4) as usize;
            if !signature[0].is_ascii_uppercase() {
                bail!(
                    "the index uses the {} extension (a split or sparse index), which is not supported",
                    String::from_utf8_lossy(signature)
                );
            }
            at += 8 + size;
        }
        Ok(Self { entries, written: (0, 0) })
    }

    pub fn write(&mut self, path: &Path) -> Result<()> {
        self.entries.sort_by(compare);
        let lock = Lock::take(path)?;
        lock.commit(&self.encode())?;
        self.written = std::fs::metadata(path).map(|m| Stat::of(&m).mtime).unwrap_or_default();
        Ok(())
    }

    pub fn encode(&self) -> Vec<u8> {
        let version: u32 = if self.entries.iter().any(|e| e.extended != 0) { 3 } else { 2 };
        let mut out = Vec::with_capacity(12 + self.entries.len() * 80);
        out.extend_from_slice(b"DIRC");
        out.extend_from_slice(&version.to_be_bytes());
        out.extend_from_slice(&(self.entries.len() as u32).to_be_bytes());
        for e in &self.entries {
            let start = out.len();
            for word in [e.ctime.0, e.ctime.1, e.mtime.0, e.mtime.1, e.dev, e.ino, e.mode, e.uid, e.gid, e.size] {
                out.extend_from_slice(&word.to_be_bytes());
            }
            out.extend_from_slice(&e.oid.0);
            let name_len = e.path.len().min(0xfff) as u16;
            let mut flags = (e.flags & 0xb000) | name_len;
            if e.extended != 0 {
                flags |= EXTENDED;
            }
            out.extend_from_slice(&flags.to_be_bytes());
            if e.extended != 0 {
                out.extend_from_slice(&e.extended.to_be_bytes());
            }
            out.extend_from_slice(&e.path);
            let length = out.len() - start;
            let padded = (length + 8) / 8 * 8;
            out.resize(start + padded, 0);
        }
        let sum: [u8; 20] = extras::digest::sha1(&out);
        out.extend_from_slice(&sum);
        out
    }

    fn position(&self, path: &[u8], stage: u8) -> std::result::Result<usize, usize> {
        self.entries.binary_search_by(|e| e.path.as_slice().cmp(path).then(e.stage().cmp(&stage)))
    }

    pub fn get(&self, path: &[u8]) -> Option<&Entry> {
        self.position(path, 0).ok().map(|i| &self.entries[i])
    }

    /// Adds or replaces the stage-0 entry for its path and drops any conflict stages of that path.
    pub fn add(&mut self, entry: Entry) {
        self.remove_path(&entry.path);
        match self.position(&entry.path, entry.stage()) {
            Ok(i) => self.entries[i] = entry,
            Err(i) => self.entries.insert(i, entry),
        }
    }

    /// Puts an entry in at its stage without touching the other stages (for conflicts).
    pub fn put(&mut self, entry: Entry) {
        match self.position(&entry.path, entry.stage()) {
            Ok(i) => self.entries[i] = entry,
            Err(i) => self.entries.insert(i, entry),
        }
    }

    /// Removes every stage of a path; true when there was one.
    pub fn remove_path(&mut self, path: &[u8]) -> bool {
        let from = self.entries.partition_point(|e| e.path.as_slice() < path);
        let count = self.entries[from..].iter().take_while(|e| e.path == path).count();
        self.entries.drain(from..from + count);
        count > 0
    }

    /// Removes everything under a folder (`dir/`).
    pub fn remove_dir(&mut self, dir: &[u8]) -> usize {
        let mut prefix = dir.to_vec();
        prefix.push(b'/');
        let before = self.entries.len();
        self.entries.retain(|e| !e.path.starts_with(&prefix));
        before - self.entries.len()
    }

    /// True when the path has an entry at any stage.
    pub fn contains(&self, path: &[u8]) -> bool {
        let at = self.entries.partition_point(|e| e.path.as_slice() < path);
        self.entries.get(at).is_some_and(|e| e.path == path)
    }

    /// True when some entry lies under the folder `dir` (so the folder holds tracked files).
    pub fn has_under(&self, dir: &[u8]) -> bool {
        let mut prefix = dir.to_vec();
        prefix.push(b'/');
        let at = self.entries.partition_point(|e| e.path.as_slice() < prefix.as_slice());
        self.entries.get(at).is_some_and(|e| e.path.starts_with(&prefix))
    }

    pub fn has_conflicts(&self) -> bool {
        self.entries.iter().any(|e| e.stage() != 0)
    }

    /// True when a file with this stat data could have changed after the index was written in the same moment.
    pub fn is_racy(&self, entry: &Entry) -> bool {
        self.written != (0, 0) && entry.mtime >= self.written
    }
}

fn be32(data: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_round_trips() {
        let mut index = Index::default();
        for path in ["b.txt", "a/x.rs", "a.txt"] {
            index.add(Entry {
                mode: 0o100644,
                oid: Oid::hash("blob", path.as_bytes()),
                size: 3,
                path: path.as_bytes().to_vec(),
                ..Entry::default()
            });
        }
        index.entries.sort_by(compare);
        let parsed = Index::parse(&index.encode()).unwrap();
        assert_eq!(parsed.entries, index.entries);
        assert_eq!(parsed.entries[0].path, b"a.txt");
        assert_eq!(parsed.entries[1].path, b"a/x.rs");
    }
}
