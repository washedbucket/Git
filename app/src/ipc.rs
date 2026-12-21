//! The commands the page can call, and the small settings file that remembers the repository between runs.
//!
//!
//! State and settings:
//!
//! `AppState` holds the repository root the user chose, behind a mutex. Every git command reads it and fails with
//! "open a repository first" when none is set.
//!
//! The settings file is `settings.json` in a `gitx` folder inside the user's config folder: `%APPDATA%` on
//! Windows, `~/Library/Application Support` on macOS, `$XDG_CONFIG_HOME` or `~/.config` elsewhere. It holds one field,
//! `repo`. Reading or writing it never fails the app; a missing or broken file means "nothing remembered".

use crate::git;
use lwlaf::host::{arg, json, reply};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Default)]
pub struct AppState {
    repo: Mutex<Option<PathBuf>>,
}

#[derive(Default, Serialize, Deserialize)]
struct Settings {
    repo: Option<String>,
}

fn settings_file() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    };
    base.unwrap_or_else(|| PathBuf::from(".")).join("gitx").join("settings.json")
}

fn load_settings() -> Settings {
    std::fs::read_to_string(settings_file()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_settings(repo: &Path) {
    let file = settings_file();
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let settings = Settings { repo: Some(repo.to_string_lossy().into_owned()) };
    if let Ok(text) = serde_json::to_string_pretty(&settings) {
        let _ = std::fs::write(file, text);
    }
}

impl AppState {
    fn current(&self) -> Result<PathBuf, String> {
        self.repo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| "open a repository first".to_string())
    }

    fn set(&self, path: PathBuf) {
        *self.repo.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path);
    }
}

fn adopt(app: &lwlaf::App, state: &AppState, path: &Path) -> Result<String, String> {
    let root = git::root(path).map_err(|e| e.to_string())?;
    app.grant_path(&root, true);
    save_settings(&root);
    state.set(root.clone());
    app.set_title(&format!(
        "Cascade Git - {}",
        root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    ));
    Ok(root.to_string_lossy().into_owned())
}

/// Used at startup: tries the first command-line argument, then the remembered repository, and adopts the first one that
/// is a git repository. Returns its path or `null`.
///
/// Commands:
///
/// | Command | Arguments | Returns |
/// |---|---|---|
/// | `initial_repo` | none | path or `null` |
/// | `pick_folder` | none | path, or `null` if the dialog was cancelled |
/// | `open_repo` | `path` | path |
/// | `git_status` | none | `Status` |
/// | `git_graph` | `limit` | `Graph` |
/// | `git_show` | `id` | `Diff` |
/// | `git_diff` | `staged`, `path` (optional) | `Diff` |
/// | `git_switch` | `branch`, `create` | nothing |
/// | `git_stage`, `git_unstage` | `paths` | nothing |
/// | `git_commit` | `message` | new commit id |
/// | `git_remote` | `action` (`fetch`, `pull`, `push`), `remote` | text of what happened |
///
/// `pick_folder` uses the native folder dialog of lwlaf (`lwlaf::dialog::open` with `directory: true`).
fn initial(app: &lwlaf::App, state: &AppState) -> Option<String> {
    let given = std::env::args().nth(1).map(PathBuf::from);
    let saved = load_settings().repo.map(PathBuf::from);
    given.into_iter().chain(saved).find_map(|p| adopt(app, state, &p).ok())
}

fn pick_folder(app: &lwlaf::App, state: &AppState) -> Result<Option<String>, String> {
    let options =
        lwlaf::dialog::FileDialog { directory: true, title: "Open a repository".into(), ..Default::default() };
    let Some(folder) = lwlaf::dialog::open(&options)?.and_then(|f| f.into_iter().next()) else { return Ok(None) };
    // Resolves a path to the work tree root of the repository that contains it, grants the page access to it, remembers it,
    // stores it as the current repository and puts its folder name in the window title. This is the one place a repository
    // is chosen.
    adopt(app, state, &folder).map(Some)
}

fn remote(action: &str, path: &Path, remote: &str) -> Result<String, String> {
    match action {
        "fetch" => git::fetch(path, remote),
        "pull" => git::pull(path, remote),
        "push" => git::push(path, remote),
        other => Err(anyhow::anyhow!("unknown remote action {other}")),
    }
    .map_err(|e| e.to_string())
}

pub fn lwlaf_commands(builder: lwlaf::Builder) -> lwlaf::Builder {
    builder
        .command("initial_repo", |_args, app| json(initial(app, &app.state::<AppState>())))
        .command("pick_folder", |_args, app| reply(pick_folder(app, &app.state::<AppState>())))
        .command("open_repo", |args, app| {
            reply(adopt(app, &app.state::<AppState>(), Path::new(&arg::<String>(&args, "path")?)))
        })
        .command("git_status", |_args, app| reply(git::status(&app.state::<AppState>().current()?)))
        .command("git_graph", |args, app| {
            reply(git::graph(&app.state::<AppState>().current()?, arg::<usize>(&args, "limit")?))
        })
        .command("git_show", |args, app| {
            reply(git::show(&app.state::<AppState>().current()?, &arg::<String>(&args, "id")?))
        })
        .command("git_diff", |args, app| {
            reply(git::diff(
                &app.state::<AppState>().current()?,
                arg::<bool>(&args, "staged")?,
                arg::<Option<String>>(&args, "path")?.as_deref(),
            ))
        })
        .command("git_switch", |args, app| {
            reply(git::switch(
                &app.state::<AppState>().current()?,
                &arg::<String>(&args, "branch")?,
                arg::<bool>(&args, "create")?,
            ))
        })
        .command("git_stage", |args, app| {
            reply(git::stage(&app.state::<AppState>().current()?, &arg::<Vec<String>>(&args, "paths")?))
        })
        .command("git_unstage", |args, app| {
            reply(git::unstage(&app.state::<AppState>().current()?, &arg::<Vec<String>>(&args, "paths")?))
        })
        .command("git_commit", |args, app| {
            reply(git::commit(&app.state::<AppState>().current()?, &arg::<String>(&args, "message")?))
        })
        .command("git_remote", |args, app| {
            reply(remote(
                &arg::<String>(&args, "action")?,
                &app.state::<AppState>().current()?,
                &arg::<String>(&args, "remote")?,
            ))
        })
}
