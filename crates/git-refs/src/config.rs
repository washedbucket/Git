//! Git's configuration files: the user's (`~/.gitconfig`, `$XDG_CONFIG_HOME/git/config`) and the repository's
//! (`.git/config`), read in that order so the repository wins, with `include.path` followed. Values are looked up as
//! `section.key` or `section.subsection.key`; the repository's file can be changed in place, keeping its comments.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct Config {
    /// (section, subsection, key, value) in file order; section and key in lower case.
    entries: Vec<(String, Option<String>, String, String)>,
}

impl Config {
    /// The user's files, then the repository's.
    pub fn load(git_dir: Option<&Path>) -> Self {
        let mut config = Self::default();
        if let Some(home) = home() {
            let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
            config.read_file(&xdg.join("git").join("config"), 0);
            config.read_file(&home.join(".gitconfig"), 0);
        }
        if let Some(dir) = git_dir {
            config.read_file(&dir.join("config"), 0);
        }
        config
    }

    pub fn read_file(&mut self, path: &Path, depth: usize) {
        let Ok(text) = std::fs::read_to_string(path) else { return };
        let parsed = parse(&text);
        for entry in parsed {
            if entry.0 == "include" && entry.2 == "path" && depth < 10 {
                let target = expand(&entry.3, path.parent().unwrap_or(Path::new(".")));
                self.read_file(&target, depth + 1);
            }
            self.entries.push(entry);
        }
    }

    /// A setting that holds for this run only (`git -c name=value`); it wins over the files.
    pub fn set_override(&mut self, name: &str, value: &str) {
        if let Some((section, sub, key)) = split_name(name) {
            self.entries.push((section, sub, key, value.to_string()));
        }
    }

    /// The last value of `name` (`section.key` or `section.sub.key`).
    pub fn get(&self, name: &str) -> Option<&str> {
        let (section, sub, key) = split_name(name)?;
        self.entries
            .iter()
            .rev()
            .find(|(s, b, k, _)| *s == section && b.as_deref() == sub.as_deref() && *k == key)
            .map(|e| e.3.as_str())
    }

    pub fn get_all(&self, name: &str) -> Vec<&str> {
        let Some((section, sub, key)) = split_name(name) else { return Vec::new() };
        self.entries
            .iter()
            .filter(|(s, b, k, _)| *s == section && b.as_deref() == sub.as_deref() && *k == key)
            .map(|e| e.3.as_str())
            .collect()
    }

    pub fn get_bool(&self, name: &str) -> Option<bool> {
        self.get(name).map(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "1" | ""))
    }

    /// The subsections of `section` (remote names, branch names).
    pub fn subsections(&self, section: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .entries
            .iter()
            .filter(|(s, b, ..)| s == section && b.is_some())
            .filter_map(|(_, b, ..)| b.clone())
            .collect();
        out.dedup();
        let mut seen = std::collections::HashSet::new();
        out.retain(|x| seen.insert(x.clone()));
        out
    }
}

pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

fn expand(path: &str, relative_to: &Path) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = home()
    {
        return home.join(rest);
    }
    let p = PathBuf::from(path);
    if p.is_absolute() { p } else { relative_to.join(p) }
}

fn split_name(name: &str) -> Option<(String, Option<String>, String)> {
    let first = name.find('.')?;
    let last = name.rfind('.')?;
    let section = name[..first].to_ascii_lowercase();
    let key = name[last + 1..].to_ascii_lowercase();
    let sub = (last > first).then(|| name[first + 1..last].to_string());
    Some((section, sub, key))
}

fn parse(text: &str) -> Vec<(String, Option<String>, String, String)> {
    let mut out = Vec::new();
    let mut section = String::new();
    let mut sub: Option<String> = None;
    let mut lines = text.lines();
    while let Some(raw) = lines.next() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let mut rest = line;
        if line.starts_with('[') {
            let Some(end) = line.find(']') else { continue };
            let header = &line[1..end];
            if let Some(quote) = header.find('"') {
                section = header[..quote].trim().to_ascii_lowercase();
                sub = Some(header[quote + 1..].trim_end_matches('"').replace("\\\"", "\"").replace("\\\\", "\\"));
            } else if let Some((s, b)) = header.split_once('.') {
                section = s.trim().to_ascii_lowercase();
                sub = Some(b.trim().to_ascii_lowercase());
            } else {
                section = header.trim().to_ascii_lowercase();
                sub = None;
            }
            rest = line[end + 1..].trim();
            if rest.is_empty() || rest.starts_with('#') || rest.starts_with(';') {
                continue;
            }
        }
        let (key, value) = match rest.split_once('=') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), v.to_string()),
            None => (rest.trim().to_ascii_lowercase(), "true".to_string()),
        };
        // A value may go on over lines ending in a backslash.
        let mut value = value;
        while value.trim_end().ends_with('\\') && !value.trim_end().ends_with("\\\\") {
            value = value.trim_end().trim_end_matches('\\').to_string();
            match lines.next() {
                Some(next) => value.push_str(next),
                None => break,
            }
        }
        out.push((section.clone(), sub.clone(), key, unquote(&value)));
    }
    out
}

/// A value without its quotes, escapes and trailing comment.
fn unquote(raw: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    let mut chars = raw.trim().chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('b') => {
                    out.pop();
                }
                Some(other) => out.push(other),
                None => {}
            },
            '#' | ';' if !quoted => break,
            other => out.push(other),
        }
    }
    out.trim_end().to_string()
}

fn quote(value: &str) -> String {
    let needs = value.starts_with(' ') || value.ends_with(' ') || value.contains(['#', ';', '"', '\\', '\n', '\t']);
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\t', "\\t");
    if needs { format!("\"{escaped}\"") } else { escaped }
}

/// Sets `name` in a config file: the last matching line is changed, or the key is added to its section (which is
/// created when missing). `None` removes every matching line.
pub fn set(path: &Path, name: &str, value: Option<&str>) -> Result<()> {
    let (section, sub, key) = split_name(name).with_context(|| format!("{name} is not a config name"))?;
    if !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') || key.is_empty() {
        bail!("{name} is not a config name");
    }
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut current: Option<(String, Option<String>)> = None;
    let mut section_end: Option<usize> = None;
    let mut matches = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            let parsed = parse(&format!("{trimmed}\nx=1"));
            current = parsed.first().map(|e| (e.0.clone(), e.1.clone()));
            // A header with nothing under it yet is still the place to add the key.
            if current.as_ref().is_some_and(|(s, b)| *s == section && *b == sub) {
                section_end = Some(i);
            }
            continue;
        }
        let here = current.as_ref().is_some_and(|(s, b)| *s == section && *b == sub);
        if here {
            section_end = Some(i);
            let parsed = parse(&format!("[x]\n{trimmed}"));
            if parsed.first().is_some_and(|e| e.2 == key) {
                matches.push(i);
            }
        }
    }
    let line = value.map(|v| format!("\t{key} = {}", quote(v)));
    match (value, matches.last()) {
        (None, _) => {
            for i in matches.into_iter().rev() {
                lines.remove(i);
            }
        }
        (Some(_), Some(&last)) => lines[last] = line.unwrap_or_default(),
        (Some(_), None) => match section_end {
            Some(end) => lines.insert(end + 1, line.unwrap_or_default()),
            None => {
                lines.push(match &sub {
                    Some(sub) => format!("[{section} \"{}\"]", sub.replace('\\', "\\\\").replace('"', "\\\"")),
                    None => format!("[{section}]"),
                });
                lines.push(line.unwrap_or_default());
            }
        },
    }
    let mut out = lines.join("\n");
    out.push('\n');
    let lock = crate::refs::Lock::take(path)?;
    lock.commit(out.as_bytes())
}

/// Removes a whole section (such as `remote "origin"`).
pub fn remove_section(path: &Path, section: &str, sub: Option<&str>) -> Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut out = String::new();
    let mut skipping = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            let parsed = parse(&format!("{trimmed}\nx=1"));
            skipping = parsed.first().is_some_and(|e| e.0 == section.to_ascii_lowercase() && e.1.as_deref() == sub);
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    let lock = crate::refs::Lock::take(path)?;
    lock.commit(out.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_found_and_changed_in_place() {
        let dir = extras::tmp::tempdir().unwrap();
        let path = dir.path().join("config");
        std::fs::write(&path, "[core]\n\tbare = false # comment\n[remote \"origin\"]\n\turl = https://example.com/a.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n").unwrap();
        let mut config = Config::default();
        config.read_file(&path, 0);
        assert_eq!(config.get("core.bare"), Some("false"));
        assert_eq!(config.get("remote.origin.url"), Some("https://example.com/a.git"));
        assert_eq!(config.subsections("remote"), vec!["origin".to_string()]);
        set(&path, "remote.origin.url", Some("https://example.com/b.git")).unwrap();
        set(&path, "branch.main.remote", Some("origin")).unwrap();
        set(&path, "user.name", Some("A \"quoted\" name")).unwrap();
        let mut config = Config::default();
        config.read_file(&path, 0);
        assert_eq!(config.get("remote.origin.url"), Some("https://example.com/b.git"));
        assert_eq!(config.get("branch.main.remote"), Some("origin"));
        assert_eq!(config.get("user.name"), Some("A \"quoted\" name"));
        assert!(std::fs::read_to_string(&path).unwrap().contains("# comment"));
    }
}
