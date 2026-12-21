//! Ignore rules: `.gitignore` in every folder, `.git/info/exclude` and the user's `core.excludesFile`, with git's
//! pattern language (`*`, `?`, `[a-z]`, `**`, a leading `/` to anchor, a trailing `/` for folders only, `!` to undo).
//! A rule in a deeper folder wins over one above it, and a later line over an earlier one.

use std::path::Path;

#[derive(Debug, Clone)]
struct Rule {
    pattern: Vec<u8>,
    negate: bool,
    dir_only: bool,
    /// Matches against the whole path from the rule's folder rather than only the name.
    anchored: bool,
    /// The folder the rule's file is in, relative to the repository root (empty for the root), with a trailing `/`.
    base: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct Ignore {
    /// Rules in the order they apply: global files first, then deeper folders later.
    rules: Vec<Rule>,
}

impl Ignore {
    /// The rules that hold everywhere: the user's excludes file and `.git/info/exclude`.
    pub fn new(git_dir: &Path, excludes_file: Option<&Path>) -> Self {
        let mut ignore = Self::default();
        if let Some(file) = excludes_file
            && let Ok(text) = std::fs::read(file)
        {
            ignore.add(&text, b"");
        }
        if let Ok(text) = std::fs::read(git_dir.join("info").join("exclude")) {
            ignore.add(&text, b"");
        }
        ignore
    }

    /// Adds the lines of an ignore file found in folder `base` (relative, empty for the root).
    pub fn add(&mut self, text: &[u8], base: &[u8]) {
        let mut base = base.to_vec();
        if !base.is_empty() && !base.ends_with(b"/") {
            base.push(b'/');
        }
        for raw in text.split(|b| *b == b'\n') {
            let mut line = raw.strip_suffix(b"\r").unwrap_or(raw).to_vec();
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            // Trailing spaces are dropped unless escaped.
            while line.last() == Some(&b' ') && !line.ends_with(b"\\ ") {
                line.pop();
            }
            let mut negate = false;
            if line[0] == b'!' {
                negate = true;
                line.remove(0);
            } else if line.starts_with(b"\\!") || line.starts_with(b"\\#") {
                line.remove(0);
            }
            let dir_only = line.ends_with(b"/");
            if dir_only {
                line.pop();
            }
            if line.is_empty() {
                continue;
            }
            let anchored = line.contains(&b'/');
            if line[0] == b'/' {
                line.remove(0);
            }
            self.rules.push(Rule { pattern: line, negate, dir_only, anchored, base: base.clone() });
        }
    }

    /// Reads `.gitignore` in a folder of the work tree (relative path `base`), if it has one.
    pub fn add_folder(&mut self, root: &Path, base: &[u8]) {
        let folder =
            if base.is_empty() { root.to_path_buf() } else { root.join(String::from_utf8_lossy(base).as_ref()) };
        if let Ok(text) = std::fs::read(folder.join(".gitignore")) {
            self.add(&text, base);
        }
    }

    /// Whether `path` (relative to the root, `/`-separated) is ignored. Rules are looked at from the last to the first
    /// and the first that matches decides.
    pub fn is_ignored(&self, path: &[u8], is_dir: bool) -> bool {
        for rule in self.rules.iter().rev() {
            if rule.dir_only && !is_dir {
                continue;
            }
            let Some(relative) = path.strip_prefix(rule.base.as_slice()) else { continue };
            let matched = if rule.anchored {
                wildmatch(&rule.pattern, relative, true)
            } else {
                let name = relative.rsplit(|b| *b == b'/').next().unwrap_or(relative);
                wildmatch(&rule.pattern, name, false)
            };
            if matched {
                return !rule.negate;
            }
        }
        false
    }

    /// A point to go back to when leaving a folder whose `.gitignore` was added.
    pub fn mark(&self) -> usize {
        self.rules.len()
    }

    pub fn reset(&mut self, mark: usize) {
        self.rules.truncate(mark);
    }

    /// The number of rules (for tests and diagnostics).
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
}

/// Git's wildmatch: `*` and `?` do not cross `/` when `pathname` is set, `**` does when it is a whole component.
pub fn wildmatch(pattern: &[u8], text: &[u8], pathname: bool) -> bool {
    matches(pattern, text, pathname)
}

fn matches(p: &[u8], t: &[u8], pathname: bool) -> bool {
    let (mut pi, mut ti) = (0, 0);
    // Where to go back to when a `*` must take one more character.
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() || pi < p.len() {
        if pi < p.len() {
            match p[pi] {
                b'*' => {
                    let double = p.get(pi + 1) == Some(&b'*');
                    if double && pathname {
                        // `**/` matches zero or more folders, `/**` everything below, `a/**/b` any depth between.
                        let at_start = pi == 0 || p[pi - 1] == b'/';
                        let mut next = pi + 2;
                        while next < p.len() && p[next] == b'*' {
                            next += 1;
                        }
                        let at_end = next == p.len() || p[next] == b'/';
                        if at_start && at_end {
                            if next == p.len() {
                                return true;
                            }
                            // Try the rest after `**/` at every folder boundary (including none).
                            let rest = &p[next + 1..];
                            let mut from = ti;
                            loop {
                                if matches(rest, &t[from..], pathname) {
                                    return true;
                                }
                                match t[from..].iter().position(|b| *b == b'/') {
                                    Some(slash) => from += slash + 1,
                                    None => return false,
                                }
                            }
                        }
                    }
                    let mut next = pi + 1;
                    while next < p.len() && p[next] == b'*' {
                        next += 1;
                    }
                    star = Some((next, ti));
                    pi = next;
                    continue;
                }
                b'?' if ti < t.len() && !(pathname && t[ti] == b'/') => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                b'[' if ti < t.len() => {
                    if let Some((matched, len)) = class(&p[pi..], t[ti]) {
                        if matched && !(pathname && t[ti] == b'/') {
                            pi += len;
                            ti += 1;
                            continue;
                        }
                    } else if t[ti] == b'[' {
                        pi += 1;
                        ti += 1;
                        continue;
                    }
                }
                b'\\' if pi + 1 < p.len() && ti < t.len() && p[pi + 1] == t[ti] => {
                    pi += 2;
                    ti += 1;
                    continue;
                }
                c if ti < t.len() && c == t[ti] && c != b'*' && c != b'?' && c != b'[' && c != b'\\' => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                _ => {}
            }
        }
        // No match here: let the last `*` take one more character, unless that would cross a `/`.
        match star {
            Some((after, taken)) if taken < t.len() && !(pathname && t[taken] == b'/') => {
                star = Some((after, taken + 1));
                pi = after;
                ti = taken + 1;
            }
            _ => return false,
        }
    }
    true
}

/// A bracket expression at the start of `p`: whether `c` is in it, and how long the expression is.
fn class(p: &[u8], c: u8) -> Option<(bool, usize)> {
    let mut i = 1;
    let negate = matches!(p.get(i), Some(b'!') | Some(b'^'));
    if negate {
        i += 1;
    }
    let mut found = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == b']' && !first {
            return Some((found != negate, i + 1));
        }
        first = false;
        if p[i] == b'[' && p.get(i + 1) == Some(&b':') {
            let end = p[i + 2..].windows(2).position(|w| w == b":]")? + i + 2;
            let name = &p[i + 2..end];
            let hit = match name {
                b"alnum" => c.is_ascii_alphanumeric(),
                b"alpha" => c.is_ascii_alphabetic(),
                b"digit" => c.is_ascii_digit(),
                b"lower" => c.is_ascii_lowercase(),
                b"upper" => c.is_ascii_uppercase(),
                b"space" => c.is_ascii_whitespace(),
                b"punct" => c.is_ascii_punctuation(),
                b"xdigit" => c.is_ascii_hexdigit(),
                b"blank" => c == b' ' || c == b'\t',
                b"cntrl" => c.is_ascii_control(),
                b"graph" => c.is_ascii_graphic(),
                b"print" => c.is_ascii_graphic() || c == b' ',
                _ => false,
            };
            found |= hit;
            i = end + 2;
            continue;
        }
        let mut low = p[i];
        if low == b'\\' && i + 1 < p.len() {
            i += 1;
            low = p[i];
        }
        if p.get(i + 1) == Some(&b'-') && p.get(i + 2).is_some_and(|b| *b != b']') {
            let mut high = p[i + 2];
            let mut step = 3;
            if high == b'\\' && i + 3 < p.len() {
                high = p[i + 3];
                step = 4;
            }
            found |= (low..=high).contains(&c);
            i += step;
        } else {
            found |= low == c;
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_like_git() {
        assert!(wildmatch(b"*.rs", b"main.rs", true));
        assert!(!wildmatch(b"*.rs", b"src/main.rs", true));
        assert!(wildmatch(b"**/*.rs", b"src/a/main.rs", true));
        assert!(wildmatch(b"**/*.rs", b"main.rs", true));
        assert!(wildmatch(b"src/**", b"src/a/b", true));
        assert!(wildmatch(b"a/**/b", b"a/b", true));
        assert!(wildmatch(b"a/**/b", b"a/x/y/b", true));
        assert!(wildmatch(b"[a-c]?.txt", b"bx.txt", true));
        assert!(!wildmatch(b"[!a-c]?.txt", b"bx.txt", true));
        assert!(wildmatch(b"[[:digit:]]*", b"7up", true));
        assert!(wildmatch(b"\\*", b"*", true));
    }

    #[test]
    fn deeper_and_later_rules_win() {
        let mut ignore = Ignore::default();
        ignore.add(b"*.log\ntarget/\n/build\n!keep.log\n", b"");
        ignore.add(b"!*.log\n", b"sub");
        assert!(ignore.is_ignored(b"a.log", false));
        assert!(!ignore.is_ignored(b"keep.log", false));
        assert!(!ignore.is_ignored(b"sub/a.log", false));
        assert!(ignore.is_ignored(b"x/target", true));
        assert!(!ignore.is_ignored(b"x/target", false));
        assert!(ignore.is_ignored(b"build", true));
        assert!(!ignore.is_ignored(b"x/build", true));
    }
}
