//! Handing the terminal to the user's `git difftool`, or their editor, and
//! taking it back.
//!
//! The TUI must be fully torn down first, or an interactive tool like vimdiff
//! draws into a screen ratatui still owns. That teardown is also why a failure
//! here needs care: git writes its complaint to the normal screen, and we take
//! that screen away in the same instant by re-entering the alternate one. So we
//! keep a copy of what the tool said and hand it back as a modal - without it,
//! a difftool that cannot run looks exactly like a key that did nothing.

use super::suspended;
use super::widgets::Modal;
use crate::git::{git_capture, git_words};
use ratatui::DefaultTerminal;
use std::io::{self, Read};
use std::process::{Command, ExitStatus, Stdio};

/// git's magic empty-tree hash - the "before" side for a root commit that has no
/// parent to diff against.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// How many lines of the tool's complaint the modal keeps: enough to explain a
/// failure, never enough to fill the screen with it.
const MAX_ERR_LINES: usize = 40;

/// The one-off alias `run_editor` has git run the editor as.
const EDITOR_ALIAS: &str = "sluuz-editor";

/// What came back from handing the terminal over.
pub enum DiffTool {
    /// The tool ran and had nothing to say.
    Quiet,
    /// A one-liner for the status line: something happened, but there is
    /// nothing to read about it.
    Note(String),
    /// It failed and said why. The caller shows this until it is dismissed.
    Failed(Modal),
}

/// Is a difftool configured? `git difftool` uses `diff.tool`, falling back to
/// `merge.tool`. We check up front so that, if neither is set, we can show a
/// helpful message instead of tearing down the TUI only for git to error out.
fn has_difftool(dir: &str) -> bool {
    ["diff.tool", "merge.tool"]
        .iter()
        .any(|k| git_capture(dir, &["config", k]).is_some_and(|v| !v.is_empty()))
}

/// Open one commit's file in the user's difftool, comparing it against its first
/// parent (or the empty tree for a root commit), as `git show` displays it. A
/// renamed file is given `orig`, the path it had in that parent, so the tool
/// opens the old file against the new one.
pub fn difftool_commit(
    terminal: &mut DefaultTerminal,
    enhanced: bool,
    dir: &str,
    hash: &str,
    path: &str,
    orig: Option<&str>,
) -> DiffTool {
    let base = if commit_has_parent(dir, hash) {
        format!("{hash}^")
    } else {
        EMPTY_TREE.to_string()
    };
    let mut args = vec!["-M", &base, hash, "--"];
    args.extend(orig);
    args.push(path);
    run_difftool(terminal, enhanced, dir, &args)
}

fn commit_has_parent(dir: &str, hash: &str) -> bool {
    git_capture(dir, &["rev-list", "--parents", "-n", "1", hash])
        .map(|s| s.split_whitespace().count() > 1)
        .unwrap_or(false)
}

/// Suspend the TUI, run `git -C <dir> difftool -y <args>` with the terminal
/// handed over (so a terminal tool like vimdiff works), then re-enter. Bails
/// cleanly - no screen flicker - when no difftool is configured.
pub fn run_difftool(
    terminal: &mut DefaultTerminal,
    enhanced: bool,
    dir: &str,
    args: &[&str],
) -> DiffTool {
    if !has_difftool(dir) {
        return DiffTool::Failed(Modal::new(
            " no difftool configured ",
            "Enter hands the file to `git difftool`, but neither diff.tool nor \
             merge.tool is set, so there is nothing to open it with.\n\n\
             Set one and try again, for example:\n\n    \
             git config --global diff.tool vimdiff\n\n\
             `git difftool --tool-help` lists the tools your git can drive.",
        ));
    }

    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).arg("difftool").arg("-y").args(args);
    let outcome = suspended(terminal, enhanced, || handoff(cmd));
    let _ = terminal.clear();

    match outcome {
        Err(_) => DiffTool::Failed(Modal::new(
            " difftool would not start ",
            "could not run `git difftool`: check that `git` is on your PATH",
        )),
        Ok((status, said)) if !status.success() => {
            let ended = ended(status);
            let said = tail(&said);
            if said.is_empty() {
                // A tool that ran fine and was quit with a non-zero code (vim's
                // `:cq`) has nothing to explain, so it doesn't get a box.
                DiffTool::Note(format!("difftool {ended}"))
            } else {
                DiffTool::Failed(Modal::new(
                    " difftool failed ",
                    format!("git difftool {ended}.\n\n{said}"),
                ))
            }
        }
        Ok(_) => DiffTool::Quiet,
    }
}

/// Open `path`, relative to `dir`, in the editor git starts for a commit
/// message: `git var GIT_EDITOR` picks `$GIT_EDITOR`, `core.editor`,
/// `$VISUAL`, `$EDITOR`, then git's default. The answer is a shell snippet,
/// so git runs it too, as a one-off `!` alias: git knows where its own `sh`
/// is, and Git for Windows leaves it off PATH.
pub fn run_editor(
    terminal: &mut DefaultTerminal,
    enhanced: bool,
    dir: &str,
    path: &str,
) -> DiffTool {
    let Some(editor) = git_capture(dir, &["var", "GIT_EDITOR"]).filter(|e| !e.is_empty()) else {
        return DiffTool::Failed(Modal::new(
            "no editor",
            "`git var GIT_EDITOR` named none: set one with \
             `git config --global core.editor <editor>`",
        ));
    };
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .arg("-c")
        .arg(format!("alias.{EDITOR_ALIAS}=!{editor}"))
        .arg(EDITOR_ALIAS)
        .arg(path);
    let outcome = suspended(terminal, enhanced, || handoff(cmd));
    let _ = terminal.clear();

    match outcome {
        Err(_) => DiffTool::Failed(Modal::new(
            "editor would not start",
            format!("could not run `git` to start `{editor}`: check that `git` is on your PATH"),
        )),
        Ok((status, said)) if !status.success() => {
            // git names the alias only when it could not start the editor,
            // and then the exit status is git's own
            let unstarted = said.contains(EDITOR_ALIAS);
            let kept: Vec<&str> = said.lines().filter(|l| !l.contains(EDITOR_ALIAS)).collect();
            let said = git_words(&kept.join("\n"));
            if unstarted {
                return DiffTool::Failed(Modal::new(
                    "editor would not start",
                    format!(
                        "could not start `{editor}`: set another with \
                         `git config --global core.editor <editor>`\n\n{said}"
                    ),
                ));
            }
            let ended = ended(status);
            if said.is_empty() {
                DiffTool::Note(format!("`{editor}` {ended}"))
            } else {
                DiffTool::Failed(Modal::new(
                    "editor failed",
                    format!("`{editor}` {ended}:\n\n{said}"),
                ))
            }
        }
        Ok(_) => DiffTool::Quiet,
    }
}

/// How a program that did not succeed ended, as the words after its name.
fn ended(status: ExitStatus) -> String {
    match status.code() {
        Some(c) => format!("exited with status {c}"),
        None => "was ended by a signal".to_string(),
    }
}

/// Run `cmd` with the terminal handed over, keeping a copy of its stderr.
/// A thread drains the pipe while the tool runs, so a chatty one can't fill it
/// and hang waiting for someone to read.
fn handoff(mut cmd: Command) -> io::Result<(ExitStatus, String)> {
    let mut child = cmd.stderr(Stdio::piped()).spawn()?;

    let mut pipe = child.stderr.take().expect("stderr is piped");
    let drain = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    });
    let status = child.wait()?;
    let said = drain.join().unwrap_or_default();
    Ok((status, String::from_utf8_lossy(&said).into_owned()))
}

/// The tail of what the tool printed: blanks dropped and consecutive repeats
/// collapsed, because `difftool -y` walks a file at a time and says the same
/// thing about each one.
fn tail(said: &str) -> String {
    let mut lines: Vec<&str> = said
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        .collect();
    lines.dedup();
    let start = lines.len().saturating_sub(MAX_ERR_LINES);
    lines[start..].join("\n")
}
