//! `mount` registers the window's state and commands on a LwLaF builder. `gitx-gui` uses it, and the Cascade desktop app uses it to show the same interface inside its own window.

mod git;
mod ipc;

pub fn mount(builder: lwlaf::Builder) -> lwlaf::Builder {
    ipc::lwlaf_commands(builder.manage(ipc::AppState::default()))
}
