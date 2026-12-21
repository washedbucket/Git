//! `gitx`: the engine as a command (see `git::cli`), with an MCP server for agents.

use anyhow::{Context, Result};

fn take_flag(args: &mut Vec<String>, names: &[&str]) -> bool {
    let before = args.len();
    args.retain(|a| !names.contains(&a.as_str()));
    before != args.len()
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(feature = "mcp")]
    if args.first().map(String::as_str) == Some("mcp") {
        args.remove(0);
        let result = mcp(take_flag(&mut args, &["--write"]), take_flag(&mut args, &["--network"]));
        if let Err(error) = result {
            eprintln!("fatal: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    let directory = std::env::current_dir().unwrap_or_else(|_| ".".into());
    let mut stdin = Vec::new();
    if args.iter().any(|a| a == "--contents") {
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut stdin);
    }
    let out = git::cli::run(&directory, std::mem::take(&mut args), &stdin);
    use std::io::Write;
    let _ = std::io::stdout().write_all(&out.stdout);
    let _ = std::io::stderr().write_all(&out.stderr);
    std::process::exit(out.status);
}

/// The most output one command hands back to the model; the rest is cut with a note.
#[cfg(feature = "mcp")]
const MCP_OUTPUT: usize = 256 << 10;

/// `gitx mcp`: one tool that runs a gitx command in a repository. Each call runs this program again,
/// so a command that fails or exits cannot take the server down, and no shell is involved.
#[cfg(feature = "mcp")]
fn mcp(write: bool, network: bool) -> Result<()> {
    /// What an agent may run is decided when the server starts, not by the agent: reading always, changing the
    /// repository with --write, talking to remotes with --network.
    const READ: [&str; 9] =
        ["status", "log", "diff", "show", "ls-files", "rev-parse", "cat-file", "merge-base", "count-objects"];
    const NETWORK: [&str; 5] = ["clone", "fetch", "pull", "push", "ls-remote"];
    use extras::mcp::{Tool, serve_stdio, text};
    let program = std::env::current_exe().context("cannot find this program")?;
    let tools = [Tool {
        name: "git",
        description: "Run a gitx command (git in pure Rust; hooks and filter programs never run) in a repository: status, log, diff, show, ls-files, rev-parse, cat-file and merge-base always; add, commit, branch, switch, merge, stash and the other changing commands when the server allows writing; clone, fetch, pull and push when it allows the network.",
        schema: serde_json::json!({
            "type": "object",
            "properties": {
                "directory": { "type": "string", "description": "The repository folder, or any folder inside it." },
                "arguments": { "type": "array", "items": { "type": "string" }, "description": "The command and its arguments, one per item, such as [\"log\", \"--oneline\", \"-n\", \"5\"]." }
            },
            "required": ["directory", "arguments"]
        }),
    }];
    serve_stdio("gitx", env!("CARGO_PKG_VERSION"), &tools, |_, arguments| {
        let list = arguments.get("arguments").and_then(|a| a.as_array()).ok_or("the argument arguments is missing")?;
        let list: Vec<&str> =
            list.iter().map(|a| a.as_str().ok_or("every argument must be text")).collect::<Result<_, _>>()?;
        let command = *list.first().ok_or("arguments needs a command")?;
        if command == "mcp" {
            return Err("mcp cannot be run from inside the server".to_string());
        }
        if NETWORK.contains(&command) {
            if !network {
                return Err(format!("{command} talks to a remote; the server was started without --network"));
            }
        } else if !READ.contains(&command) && !write {
            return Err(format!("{command} can change the repository; the server was started without --write"));
        }
        let output = std::process::Command::new(&program)
            .args(&list)
            .current_dir(text(arguments, "directory")?)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| e.to_string())?;
        let mut out = String::from_utf8_lossy(&output.stdout).into_owned();
        out.push_str(&String::from_utf8_lossy(&output.stderr));
        if out.len() > MCP_OUTPUT {
            let mut cut = MCP_OUTPUT;
            while !out.is_char_boundary(cut) {
                cut -= 1;
            }
            out.truncate(cut);
            out.push_str("\n[output cut]");
        }
        if output.status.success() { Ok(out) } else { Err(out) }
    })?;
    Ok(())
}
