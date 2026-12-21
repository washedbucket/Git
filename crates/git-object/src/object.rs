//! The four kinds of object and their formats: blobs (file content), trees (folders), commits and annotated tags,
//! read from and written to exactly the bytes git uses, so the names come out the same as git's.

use crate::oid::Oid;
use anyhow::{Context, Result, bail, ensure};
use std::cmp::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Commit,
    Tree,
    Blob,
    Tag,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Tag => "tag",
        }
    }

    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "commit" => Self::Commit,
            "tree" => Self::Tree,
            "blob" => Self::Blob,
            "tag" => Self::Tag,
            other => bail!("unknown object kind {other}"),
        })
    }

    /// The type number packs use.
    pub fn pack_code(self) -> u8 {
        match self {
            Self::Commit => 1,
            Self::Tree => 2,
            Self::Blob => 3,
            Self::Tag => 4,
        }
    }

    pub fn from_pack_code(code: u8) -> Result<Self> {
        Ok(match code {
            1 => Self::Commit,
            2 => Self::Tree,
            3 => Self::Blob,
            4 => Self::Tag,
            other => bail!("pack object type {other} is not a base object"),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub kind: Kind,
    pub data: Vec<u8>,
}

impl Object {
    pub fn oid(&self) -> Oid {
        Oid::hash(self.kind.name(), &self.data)
    }
}

/// File modes git records.
pub mod mode {
    pub const TREE: u32 = 0o040000;
    pub const FILE: u32 = 0o100644;
    pub const EXECUTABLE: u32 = 0o100755;
    pub const SYMLINK: u32 = 0o120000;
    pub const GITLINK: u32 = 0o160000;

    pub fn is_tree(mode: u32) -> bool {
        mode & 0o170000 == TREE
    }

    pub fn is_blob(mode: u32) -> bool {
        matches!(mode & 0o170000, 0o100000 | SYMLINK)
    }

    /// The mode git stores for a file mode it is given (any regular file becomes 644 or 755).
    pub fn normalize(mode: u32) -> u32 {
        match mode & 0o170000 {
            0o100000 => {
                if mode & 0o111 != 0 {
                    EXECUTABLE
                } else {
                    FILE
                }
            }
            other => other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: u32,
    pub name: Vec<u8>,
    pub oid: Oid,
}

impl TreeEntry {
    pub fn is_tree(&self) -> bool {
        mode::is_tree(self.mode)
    }
}

/// Git's tree order: names compare as bytes, with a folder's name compared as if it ended in `/`.
pub fn tree_order(a: &[u8], a_tree: bool, b: &[u8], b_tree: bool) -> Ordering {
    let common = a.len().min(b.len());
    match a[..common].cmp(&b[..common]) {
        Ordering::Equal => {}
        other => return other,
    }
    let next = |name: &[u8], tree: bool| name.get(common).copied().or(if tree { Some(b'/') } else { None });
    next(a, a_tree).cmp(&next(b, b_tree))
}

pub fn parse_tree(data: &[u8]) -> Result<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let space = data[at..].iter().position(|b| *b == b' ').context("a tree entry has no mode")? + at;
        let mode =
            u32::from_str_radix(std::str::from_utf8(&data[at..space])?, 8).context("a tree entry has a bad mode")?;
        let nul = data[space + 1..].iter().position(|b| *b == 0).context("a tree entry has no name end")? + space + 1;
        let name = data[space + 1..nul].to_vec();
        ensure!(nul + 21 <= data.len(), "a tree entry is cut short");
        let oid = Oid::from_bytes(&data[nul + 1..nul + 21])?;
        entries.push(TreeEntry { mode, name, oid });
        at = nul + 21;
    }
    Ok(entries)
}

/// The bytes of a tree; the entries are put in git's order first.
pub fn write_tree(entries: &mut [TreeEntry]) -> Vec<u8> {
    entries.sort_by(|a, b| tree_order(&a.name, a.is_tree(), &b.name, b.is_tree()));
    let mut out = Vec::with_capacity(entries.len() * 40);
    for entry in entries.iter() {
        out.extend_from_slice(format!("{:o}", entry.mode).as_bytes());
        out.push(b' ');
        out.extend_from_slice(&entry.name);
        out.push(0);
        out.extend_from_slice(&entry.oid.0);
    }
    out
}

/// Who and when: `Name <email> 1700000000 +0100`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signature {
    pub name: String,
    pub email: String,
    /// Seconds since 1970.
    pub time: i64,
    /// The offset from UTC in minutes.
    pub offset: i32,
}

impl Signature {
    pub fn parse(text: &str) -> Result<Self> {
        let open = text.rfind('<').context("a signature has no email")?;
        let close = text.rfind('>').context("a signature has no email end")?;
        ensure!(close > open, "a signature is malformed");
        let name = text[..open].trim().to_string();
        let email = text[open + 1..close].to_string();
        let mut rest = text[close + 1..].split_whitespace();
        let time = rest.next().and_then(|t| t.parse().ok()).unwrap_or(0);
        let offset = rest.next().map(parse_offset).unwrap_or(0);
        Ok(Self { name, email, time, offset })
    }

    pub fn format(&self) -> String {
        let sign = if self.offset < 0 { '-' } else { '+' };
        let minutes = self.offset.abs();
        format!("{} <{}> {} {sign}{:02}{:02}", self.name, self.email, self.time, minutes / 60, minutes % 60)
    }

    /// Now, in the system's offset when it can be told (UTC otherwise).
    pub fn now(name: &str, email: &str) -> Self {
        let time =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        Self { name: name.to_string(), email: email.to_string(), time, offset: local_offset_minutes() }
    }

    /// The time as ISO 8601 with its offset, like `git log --format=%aI`.
    pub fn iso(&self) -> String {
        let local = self.time + self.offset as i64 * 60;
        let days = local.div_euclid(86_400);
        let secs = local.rem_euclid(86_400);
        let (y, m, d) = civil(days);
        let sign = if self.offset < 0 { '-' } else { '+' };
        let off = self.offset.abs();
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}{sign}{:02}:{:02}",
            secs / 3600,
            secs / 60 % 60,
            secs % 60,
            off / 60,
            off % 60
        )
    }
}

fn parse_offset(text: &str) -> i32 {
    let (sign, digits) = match text.as_bytes().first() {
        Some(b'-') => (-1, &text[1..]),
        Some(b'+') => (1, &text[1..]),
        _ => (1, text),
    };
    let value: i32 = digits.parse().unwrap_or(0);
    sign * (value / 100 * 60 + value % 100)
}

/// Days since 1970 to a calendar date (Howard Hinnant's algorithm).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// The system time zone's offset now, as git records it.
fn local_offset_minutes() -> i32 {
    use chrono::Offset;
    chrono::Local::now().offset().fix().local_minus_utc() / 60
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub tree: Oid,
    pub parents: Vec<Oid>,
    pub author: Signature,
    pub committer: Signature,
    /// Other headers (gpgsig, mergetag, encoding), kept so a rewritten commit can carry them.
    pub extra: Vec<(String, String)>,
    pub message: String,
}

impl Commit {
    pub fn parse(data: &[u8]) -> Result<Self> {
        let text = String::from_utf8_lossy(data);
        let (head, message) = text.split_once("\n\n").unwrap_or((&text, ""));
        let mut tree = None;
        let mut parents = Vec::new();
        let mut author = None;
        let mut committer = None;
        let mut extra: Vec<(String, String)> = Vec::new();
        for line in head.split('\n') {
            if let Some(rest) = line.strip_prefix(' ') {
                // A continuation of the header before (signatures span lines).
                if let Some(last) = extra.last_mut() {
                    last.1.push('\n');
                    last.1.push_str(rest);
                }
                continue;
            }
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "tree" => tree = Some(Oid::from_hex(value)?),
                "parent" => parents.push(Oid::from_hex(value)?),
                "author" => author = Some(Signature::parse(value)?),
                "committer" => committer = Some(Signature::parse(value)?),
                "" => {}
                _ => extra.push((key.to_string(), value.to_string())),
            }
        }
        Ok(Self {
            tree: tree.context("the commit has no tree")?,
            parents,
            author: author.context("the commit has no author")?,
            committer: committer.context("the commit has no committer")?,
            extra,
            message: message.to_string(),
        })
    }

    pub fn write(&self) -> Vec<u8> {
        let mut out = format!("tree {}\n", self.tree);
        for parent in &self.parents {
            out.push_str(&format!("parent {parent}\n"));
        }
        out.push_str(&format!("author {}\ncommitter {}\n", self.author.format(), self.committer.format()));
        for (key, value) in &self.extra {
            out.push_str(key);
            out.push(' ');
            out.push_str(&value.replace('\n', "\n "));
            out.push('\n');
        }
        out.push('\n');
        out.push_str(&self.message);
        out.into_bytes()
    }

    pub fn subject(&self) -> &str {
        self.message.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub object: Oid,
    pub kind: Kind,
    pub name: String,
    pub tagger: Option<Signature>,
    pub message: String,
}

impl Tag {
    pub fn parse(data: &[u8]) -> Result<Self> {
        let text = String::from_utf8_lossy(data);
        let (head, message) = text.split_once("\n\n").unwrap_or((&text, ""));
        let (mut object, mut kind, mut name, mut tagger) = (None, None, String::new(), None);
        for line in head.lines() {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "object" => object = Some(Oid::from_hex(value)?),
                "type" => kind = Some(Kind::parse(value)?),
                "tag" => name = value.to_string(),
                "tagger" => tagger = Some(Signature::parse(value)?),
                _ => {}
            }
        }
        Ok(Self {
            object: object.context("the tag has no object")?,
            kind: kind.context("the tag has no type")?,
            name,
            tagger,
            message: message.to_string(),
        })
    }

    pub fn write(&self) -> Vec<u8> {
        let mut out = format!("object {}\ntype {}\ntag {}\n", self.object, self.kind.name(), self.name);
        if let Some(tagger) = &self.tagger {
            out.push_str(&format!("tagger {}\n", tagger.format()));
        }
        out.push('\n');
        out.push_str(&self.message);
        out.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_sort_as_if_they_ended_in_a_slash() {
        assert_eq!(tree_order(b"a.txt", false, b"a", true), Ordering::Less);
        assert_eq!(tree_order(b"a-b", false, b"a", true), Ordering::Less);
        assert_eq!(tree_order(b"a0", false, b"a", true), Ordering::Greater);
        assert_eq!(tree_order(b"a", false, b"a.txt", false), Ordering::Less);
    }

    #[test]
    fn signatures_and_dates_round_trip() {
        let s = Signature::parse("Ada Lovelace <ada@example.com> 1700000000 +0130").unwrap();
        assert_eq!(s.offset, 90);
        assert_eq!(s.format(), "Ada Lovelace <ada@example.com> 1700000000 +0130");
        assert_eq!(s.iso(), "2023-11-14T23:43:20+01:30");
    }
}
