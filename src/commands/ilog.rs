//! `slu ilog` - interactive log explorer (TUI). The commits level of the drill,
//! entered directly: this repo's log, its files, and their diffs.
//!
//! Commits (top, j/k) show the selected commit's files below (Ctrl-j/k); Enter
//! opens one into a side-by-side, syntax-highlighted diff. `h`/`l` slide the
//! scope between local (unpushed), all, and pushed. Esc quits, since this is
//! where the app was entered. See `app/` for the levels above it.

use crate::app::App;
use crate::git::{git_capture, root_paths};
use std::io::{self, IsTerminal};

#[derive(clap::Args)]
pub struct Args {
    /// Include commits from all branches
    #[arg(short, long)]
    pub all: bool,

    /// Maximum number of commits to load
    #[arg(short = 'n', long, default_value_t = 200)]
    pub number: usize,

    /// Only commits that touch these paths (file or directory); diffs show just
    /// that file's change
    #[arg(value_name = "PATH")]
    pub paths: Vec<String>,
}

pub fn run(args: Args) {
    if !io::stdout().is_terminal() {
        eprintln!("slu ilog needs an interactive terminal - use `slu trace` for plain output");
        std::process::exit(1);
    }

    let paths = match root_paths(".", &args.paths) {
        Ok(paths) => paths,
        Err(said) => {
            eprintln!("{said}");
            std::process::exit(1);
        }
    };
    let repo =
        git_capture(".", &["rev-parse", "--show-toplevel"]).unwrap_or_else(|| ".".to_string());

    let mut log_args: Vec<String> = Vec::new();
    if args.all {
        log_args.push("--all".to_string());
    }
    if !paths.is_empty() {
        log_args.push("--".to_string());
        log_args.extend(paths.iter().cloned());
    }

    match App::at_commits(repo, log_args, args.number, paths) {
        Some(app) => app.run("ilog"),
        None => {
            eprintln!("no commits (or not a git repo)");
            std::process::exit(1);
        }
    }
}
