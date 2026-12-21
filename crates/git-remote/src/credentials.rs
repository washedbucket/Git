//! Where HTTPS credentials come from, without running a credential helper program: a token in the environment
//! (`CASCADE_GIT_TOKEN`, or `GH_TOKEN` / `GITHUB_TOKEN` for github.com), else the plain-text store git's `store`
//! helper writes (`~/.git-credentials`, `$XDG_CONFIG_HOME/git/credentials`).

use crate::remote::Auth;
use std::path::PathBuf;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// Credentials for an HTTPS remote address, if any are known.
pub fn lookup(url: &str) -> Option<Auth> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if let Some(token) = env("CASCADE_GIT_TOKEN") {
        let username = env("CASCADE_GIT_USER").unwrap_or_else(|| "x-access-token".into());
        return Some(Auth { username, password: token });
    }
    if host == "github.com"
        && let Some(token) = env("GH_TOKEN").or_else(|| env("GITHUB_TOKEN"))
    {
        return Some(Auth { username: "x-access-token".into(), password: token });
    }
    for file in store_files() {
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let Ok((stored, Some(auth))) = crate::remote::split_credentials(line) else { continue };
            let Ok(stored) = url::Url::parse(&stored) else { continue };
            let same_host =
                stored.host_str().is_some_and(|h| h.eq_ignore_ascii_case(&host)) && stored.scheme() == parsed.scheme();
            // A stored path limits the entry to that repository.
            let path_ok = stored.path() == "/"
                || stored.path().is_empty()
                || parsed.path().trim_end_matches(".git").starts_with(stored.path().trim_end_matches(".git"));
            if same_host && path_ok {
                return Some(auth);
            }
        }
    }
    None
}

fn store_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(home) = crate::config::home() {
        out.push(home.join(".git-credentials"));
        let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
        out.push(xdg.join("git").join("credentials"));
    }
    out
}
