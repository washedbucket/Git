//! Entry point of `gitx-gui`, the standalone desktop app for the gitx library.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

/// Builds an lwlaf `Builder` with a black background colour (the same as the page, so there is no flash while the web view
/// loads), manages one `ipc::AppState`, sets the window title in the setup hook, registers every command through
/// `ipc::lwlaf_commands` and runs the app. The exit code of the run is the process exit code; an error from lwlaf is
/// printed to standard error and exits with 1.
///
/// On Windows release builds the console window is hidden with the `windows_subsystem = "windows"` attribute.
fn main() {
    let builder =
        git_app::mount(lwlaf::Builder::new().background_color("#000000").setup(|app| app.set_title("Cascade Git")));
    let options = lwlaf::Options { source: interface(), ..Default::default() };
    match builder.run_with(options) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("gitx-gui: {e}");
            std::process::exit(1);
        }
    }
}

/// Finds the folder that holds the web part (`lwlaf.json`, `index.html`, `app.js`, `style.css`, `fonts/`). The first
/// folder that contains a `lwlaf.json` wins:
///
/// 1. the folder named by the `CASCADE_GIT_UI` environment variable,
/// 2. a `ui` folder next to the executable (an installed app),
/// 3. in debug builds only, the `ui` folder of this crate in the source tree.
///
/// If none is found, lwlaf is given no source and falls back to its own behaviour.
fn interface() -> Option<std::path::PathBuf> {
    let beside = std::env::current_exe().ok().map(|e| e.with_file_name("ui"));
    let tree = cfg!(debug_assertions).then(|| std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/ui")));
    std::env::var_os("CASCADE_GIT_UI")
        .map(std::path::PathBuf::from)
        .into_iter()
        .chain(beside)
        .chain(tree)
        .find(|ui| ui.join("lwlaf.json").is_file())
}
