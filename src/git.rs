//! Shared git utility functions used across subcommands.
//!
//! `load` holds the queries behind the interactive views. They live here rather
//! than under `tui/` because reading git is not terminal work, and a plain
//! command may need the same query.

pub mod load;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use walkdir::WalkDir;

/// ASCII unit separator - a field delimiter that won't appear in git's output,
/// so `--format` strings can split on it without quoting anything.
pub const SEP: char = '\u{1f}';

/// The most network calls `with_remote_limit` lets run at once. Repos in one
/// tree usually share a server, and sshd's default `MaxStartups 10:30:100` starts
/// resetting connections at 10 logins still in progress.
const REMOTE_JOBS: usize = 8;

/// Run `work` with its rayon iterators limited to `REMOTE_JOBS` at a time. Wrap
/// anything that opens one connection per repo, and nothing that stays on disk.
pub fn with_remote_limit<R: Send>(work: impl FnOnce() -> R + Send) -> R {
    let jobs = rayon::current_num_threads().min(REMOTE_JOBS);
    match rayon::ThreadPoolBuilder::new().num_threads(jobs).build() {
        Ok(pool) => pool.install(work),
        Err(_) => work(),
    }
}

/// How far a job over a tree of repos has got: its workers write it and whatever
/// draws it reads it.
#[derive(Default)]
pub struct Progress {
    total: AtomicUsize,
    done: AtomicUsize,
    counted: AtomicBool,
}

/// What a `Progress` can say right now.
pub enum Stage {
    /// Still walking the tree, with this many repos found so far.
    Finding(usize),
    /// `.0` of `.1` repos are finished.
    Working(usize, usize),
}

impl Progress {
    /// A job whose repos are already known, so it skips `Stage::Finding`.
    pub fn of(total: usize) -> Progress {
        let progress = Progress::default();
        progress.counted(total);
        progress
    }

    pub fn found_one(&self) {
        self.total.fetch_add(1, Ordering::Relaxed);
    }

    /// The walk is over and this is the final count.
    pub fn counted(&self, total: usize) {
        self.total.store(total, Ordering::Relaxed);
        self.counted.store(true, Ordering::Relaxed);
    }

    pub fn one_done(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stage(&self) -> Stage {
        let total = self.total.load(Ordering::Relaxed);
        if self.counted.load(Ordering::Relaxed) {
            Stage::Working(self.done.load(Ordering::Relaxed), total)
        } else {
            Stage::Finding(total)
        }
    }
}

/// Find all git repositories under `base`, searching up to `max_depth` levels deep.
/// Returns each repo's root directory (the parent of its `.git`, which is a file
/// in a worktree or a submodule). When there are none and `base` sits inside a
/// repo, that repo is the answer, so running from one of its subfolders still
/// finds it.
pub fn find_repos(base: &Path, max_depth: usize) -> Vec<PathBuf> {
    find_repos_counting(base, max_depth, &Progress::default())
}

/// `find_repos` that tells `progress` about each repo as the walk reaches it.
/// The caller still has to call `Progress::counted` with the final number.
pub fn find_repos_counting(base: &Path, max_depth: usize, progress: &Progress) -> Vec<PathBuf> {
    let found: Vec<PathBuf> = WalkDir::new(base)
        .max_depth(max_depth)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok()) // skip permission errors
        .filter(|entry| entry.file_name() == ".git")
        .inspect(|_| progress.found_one())
        .filter_map(|entry| entry.path().parent().map(Path::to_path_buf))
        .collect();
    if !found.is_empty() {
        return found;
    }
    base.to_str()
        .and_then(|b| git_capture(b, &["rev-parse", "--show-toplevel"]))
        .map(PathBuf::from)
        .into_iter()
        .collect()
}

/// `find_repos` for a command that has nothing to do without one: finding none
/// ends it, on stderr and with a failing exit, since an empty report would read
/// as "all clean".
pub fn repos_or_exit(base: &Path, max_depth: usize) -> Vec<PathBuf> {
    let repos = find_repos(base, max_depth);
    if repos.is_empty() {
        eprintln!("{}", no_repos(base, max_depth));
        std::process::exit(1);
    }
    repos
}

/// What finding no repos says, wherever it is found.
pub fn no_repos(base: &Path, max_depth: usize) -> String {
    format!(
        "no git repos in or under `{}` (looked {max_depth} levels down) - run it inside a repo, or point it at a folder that holds some",
        base.display()
    )
}

/// One repo's working-tree state: what `slu repos` prints as a row and what the
/// repos level of the interactive drill shows.
pub struct RepoStatus {
    pub name: String,
    pub path: String,
    pub branch: String,
    pub has_upstream: bool,
    pub dirty: usize,
    pub ahead: usize,
    pub behind: usize,
    /// `origin`'s URL, shortened to `host:owner/repo`. Empty when the repo has
    /// no origin.
    pub origin: String,
}

impl RepoStatus {
    /// Whether the repo needs attention: uncommitted, unpushed, or unpulled.
    pub fn needs_attention(&self) -> bool {
        self.dirty > 0 || self.ahead > 0 || self.behind > 0
    }

    /// Uncommitted work in the working tree.
    pub fn is_dirty(&self) -> bool {
        self.dirty > 0
    }

    /// Commits that exist here and on no remote.
    pub fn is_unpushed(&self) -> bool {
        self.ahead > 0
    }
}

/// Read one repo's status via `git status --porcelain=2 --branch`, which packs
/// branch, upstream, ahead/behind, and changed files into one machine-readable
/// listing.
pub fn repo_status(repo: &Path) -> RepoStatus {
    let path = repo.to_string_lossy().into_owned();
    let out = git_capture(&path, &["status", "--porcelain=2", "--branch"]).unwrap_or_default();

    let mut branch = "(detached)".to_string();
    let mut has_upstream = false;
    let mut ahead = 0usize;
    let mut behind = 0usize;
    let mut dirty = 0usize;

    for line in out.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            branch = rest.to_string();
        } else if line.starts_with("# branch.upstream ") {
            has_upstream = true;
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            // "+<ahead> -<behind>"
            for tok in rest.split_whitespace() {
                if let Some(a) = tok.strip_prefix('+') {
                    ahead = a.parse().unwrap_or(0);
                } else if let Some(b) = tok.strip_prefix('-') {
                    behind = b.parse().unwrap_or(0);
                }
            }
        } else if !line.starts_with('#') && !line.is_empty() {
            // Any non-header line is a changed/untracked entry.
            dirty += 1;
        }
    }

    // Only `origin`: it is what all but a handful of repos call their remote,
    // and a second column of URLs would cost more room than it is worth.
    let origin = git_capture(&path, &["config", "--get", "remote.origin.url"])
        .map(|u| short_remote(&u))
        .unwrap_or_default();

    RepoStatus {
        name: display_name(repo),
        path,
        branch,
        has_upstream,
        dirty,
        ahead,
        behind,
        origin,
    }
}

/// Shorten a remote URL to `host:owner/repo`, the part that identifies it.
/// Handles the scp-like form git uses for SSH (`git@host:owner/repo.git`) and
/// real URLs (`https://host/owner/repo.git`, `ssh://git@host:22/owner/repo`).
/// Anything else (a filesystem path, mostly) comes back as it went in, since
/// there is no host to pull out of it.
pub fn short_remote(url: &str) -> String {
    let url = url.trim();
    let url = url.strip_suffix('/').unwrap_or(url);
    let stripped = url.strip_suffix(".git").unwrap_or(url);

    // A real URL: <scheme>://[user@]host[:port]/path
    if let Some((_, rest)) = stripped.split_once("://") {
        let rest = rest.rsplit('@').next().unwrap_or(rest); // drop any userinfo
        let Some((hostport, path)) = rest.split_once('/') else {
            return stripped.to_string();
        };
        // Keep the host, drop the port: it identifies the server, not the repo.
        let host = hostport.split(':').next().unwrap_or(hostport);
        return format!("{host}:{path}");
    }

    // The scp-like form: [user@]host:path - but not a Windows drive (C:\…).
    if let Some((hostpart, path)) = stripped.split_once(':')
        && !path.starts_with('\\')
        && !path.starts_with('/')
        && hostpart.contains('.')
    {
        let host = hostpart.rsplit('@').next().unwrap_or(hostpart);
        return format!("{host}:{path}");
    }

    // Not a URL at all, so it is a filesystem path: a mirror, a bare repo on a
    // share, a submodule's relative origin. Those identify by their tail, and
    // the head is usually a prefix every repo in the tree shares, so keep the
    // last two components.
    let parts: Vec<&str> = stripped
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.len() > 2 {
        return format!("…/{}", parts[parts.len() - 2..].join("/"));
    }
    stripped.to_string()
}

/// Get a human-readable repo name from its path (its directory name).
pub fn display_name(repo: &Path) -> String {
    repo.canonicalize()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| repo.to_string_lossy().into_owned())
}

/// Run `git -C <repo> <args>` and return trimmed stdout, or None if git fails
/// or exits non-zero. For read-only queries where you only want the output.
pub fn git_capture(repo: &str, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Like `git_capture`, but returns stdout **untrimmed**. Use it whenever leading
/// whitespace is data - notably `git status --porcelain`, where the first column
/// is a space when a file has no staged change. Trimming would eat that space on
/// the first record and shift the whole line ("Cargo.lock" → "argo.lock").
pub fn git_capture_raw(repo: &str, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Does a fetch in this repo delete remote-tracking refs the remote no longer
/// has? `tidy` reads `[gone]`, which git only sets once that ref is actually
/// absent, so a repo that never prunes hides exactly the branches `tidy` is for
/// and reports "nothing to clean up" as though it were a fact.
///
/// `remote.<name>.prune` overrides `fetch.prune`, so it is asked first and its
/// answer is final when it has one.
pub fn prunes_on_fetch(repo: &str) -> bool {
    for key in ["remote.origin.prune", "fetch.prune"] {
        if let Some(v) = git_capture(repo, &["config", "--get", "--type=bool", key]) {
            return v == "true";
        }
    }
    false
}

/// The first non-blank line of a program's output - what a failure is reported
/// as when the whole of it would not fit.
pub fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

/// Goes before a git command whose diff the highlighter reads: a non-ASCII path
/// is then printed as it is, where git's default quotes it with its bytes in
/// octal and the quote hides the extension the syntax is picked by.
pub const RAW_PATHS: [&str; 2] = ["-c", "core.quotePath=false"];

/// A path as git prints it in a diff header, read back to the name on disk.
/// git wraps a name holding a quote, a backslash, a control character or
/// (unless `core.quotePath` is off) a non-ASCII byte in double quotes and
/// escapes those bytes, the non-ASCII ones as three octal digits.
pub fn unquote_path(printed: &str) -> String {
    let Some(inner) = printed.strip_prefix('"').and_then(|p| p.strip_suffix('"')) else {
        return printed.to_string();
    };
    let mut name = Vec::with_capacity(inner.len());
    let mut bytes = inner.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            name.push(byte);
            continue;
        }
        match bytes.next() {
            Some(b'a') => name.push(0x07),
            Some(b'b') => name.push(0x08),
            Some(b't') => name.push(b'\t'),
            Some(b'n') => name.push(b'\n'),
            Some(b'v') => name.push(0x0b),
            Some(b'f') => name.push(0x0c),
            Some(b'r') => name.push(b'\r'),
            Some(high @ b'0'..=b'3') => {
                let low = bytes.by_ref().take(2).filter(u8::is_ascii_digit);
                name.push(low.fold(high - b'0', |n, digit| (n << 3) | (digit - b'0')));
            }
            // `\"` and `\\` stand for the character itself
            Some(other) => name.push(other),
            None => {}
        }
    }
    String::from_utf8_lossy(&name).into_owned()
}

/// How many lines of git's own complaint a box shows.
const GIT_WORDS: usize = 5;

/// What git said, cut to what failed for a box: blank lines and gpg's
/// `[GNUPG:]` status lines go (git passes them on when signing fails), a line
/// repeated at once is kept once, and no more than `GIT_WORDS` lines stay.
pub fn git_words(said: &str) -> String {
    let mut lines: Vec<&str> = said
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with("[GNUPG:]"))
        .collect();
    lines.dedup();
    lines.truncate(GIT_WORDS);
    lines.join("\n")
}

/// Run `git -C <repo> <args>` and return (success, combined stdout+stderr).
/// For commands like fetch/pull where progress goes to stderr and you want to
/// report what happened regardless of exit status.
pub fn git_run(repo: &str, args: &[&str]) -> (bool, String) {
    match Command::new("git").arg("-C").arg(repo).args(args).output() {
        Ok(output) => {
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            combined.push_str(&String::from_utf8_lossy(&output.stderr));
            (output.status.success(), combined.trim().to_string())
        }
        Err(e) => (false, e.to_string()),
    }
}

/// Paths as the user typed them in `from`, rewritten relative to the repo
/// root, which is where every git call here runs from: `.env` typed in a
/// subdirectory would otherwise be read as `<root>/.env`. git reads them first
/// from where they were typed, so a path it refuses there (outside the repo,
/// unknown magic) is refused here in its words.
pub fn root_paths(from: &str, paths: &[String]) -> Result<Vec<String>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    // only git's verdict is wanted, and an exclude alone lists every file
    let check = Command::new("git")
        .arg("-C")
        .arg(from)
        .args(["ls-files", "--"])
        .args(paths)
        .stdout(Stdio::null())
        .output();
    match check {
        Ok(out) if out.status.success() => {}
        Ok(out) => return Err(git_words(&String::from_utf8_lossy(&out.stderr))),
        Err(e) => return Err(e.to_string()),
    }
    let prefix = git_capture(from, &["rev-parse", "--show-prefix"]).unwrap_or_default();
    Ok(paths.iter().map(|p| rebase_path(p, &prefix)).collect())
}

/// Rewrite one pathspec so it means from the repo root what it meant from
/// `prefix` (`git rev-parse --show-prefix`, e.g. `PROD/`, empty at the root).
/// Magic keeps its words and only its pattern moves, unless it is `top` (`:/`)
/// already.
fn rebase_path(path: &str, prefix: &str) -> String {
    if prefix.is_empty() {
        return path.to_string();
    }
    let Some(rest) = path.strip_prefix(':') else {
        return fold_path(prefix, path);
    };
    if let Some(long) = rest.strip_prefix('(') {
        return match long.split_once(')') {
            Some((magic, _)) if magic.split(',').any(|m| m.trim() == "top") => path.to_string(),
            Some((magic, pattern)) => format!(":({magic}){}", fold_path(prefix, pattern)),
            None => path.to_string(),
        };
    }
    let end = rest
        .find(|c| !matches!(c, '/' | '!' | '^'))
        .unwrap_or(rest.len());
    let (magic, after) = rest.split_at(end);
    if magic.contains('/') {
        return path.to_string();
    }
    let pattern = after.strip_prefix(':').unwrap_or(after);
    format!(":{magic}:{}", fold_path(prefix, pattern))
}

/// `prefix` and `path` joined with `.` and `..` folded away, the way git folds
/// them, so `../x` from `PROD/` is `x`, not `PROD/../x`. The root itself is
/// `.`, because git refuses an empty pathspec. `root_paths` has git refuse a
/// `..` past the root before this runs. On Windows `\` separates too, as it
/// does for git there. A rooted `path` is left to git, which reads `/x` as
/// absolute on Windows too, where Rust needs a drive letter before it says so.
fn fold_path(prefix: &str, path: &str) -> String {
    if Path::new(path).has_root() {
        return path.to_string();
    }
    let joined = format!("{prefix}{path}");
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split(|c| c == '/' || (cfg!(windows) && c == '\\')) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        return ".".to_string();
    }
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::{
        find_repos, git_capture, git_capture_raw, git_words, prunes_on_fetch, rebase_path,
        root_paths, short_remote,
    };
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A throwaway git repo under the system temp dir, named so two runs cannot
    /// collide, and deleted when it goes out of scope - including when an
    /// assertion panics, or a failing test would leave the machine dirtier than
    /// it found it. Nothing outside the temp directory is ever touched.
    struct TempRepo(PathBuf);

    impl TempRepo {
        fn new(tag: &str) -> TempRepo {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!("sluuz-{tag}-{stamp}"));
            fs::create_dir_all(&dir).expect("temp dir");
            git_capture(dir.to_str().expect("utf-8 temp path"), &["init", "-q"]).expect("git init");
            TempRepo(dir)
        }

        fn path(&self) -> &str {
            self.0.to_str().expect("utf-8 temp path")
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn set(repo: &str, key: &str, value: &str) {
        git_capture(repo, &["config", key, value]).expect("git config");
    }

    #[test]
    fn a_remotes_own_prune_setting_beats_the_general_one() {
        // Which way round this goes decides whether `tidy` tells you your list
        // may be short. Both keys are set in every case, so whatever the
        // machine running the suite has in its own git config cannot change the
        // answer.
        let dir = TempRepo::new("prune");
        let repo = dir.path();

        set(repo, "fetch.prune", "false");
        set(repo, "remote.origin.prune", "true");
        assert!(prunes_on_fetch(repo), "the remote's own setting wins");

        set(repo, "fetch.prune", "true");
        set(repo, "remote.origin.prune", "false");
        assert!(!prunes_on_fetch(repo), "and it wins in the other direction");
    }

    #[test]
    fn the_ssh_form_git_prints_by_default() {
        assert_eq!(
            short_remote("git@github.com:safteinzz/sluuz.git"),
            "github.com:safteinzz/sluuz"
        );
        assert_eq!(
            short_remote("git@gitlab.com:safteinzz/sluuz.git"),
            "gitlab.com:safteinzz/sluuz"
        );
    }

    #[test]
    fn https_urls_lose_the_scheme_and_the_dot_git() {
        assert_eq!(
            short_remote("https://gitlab.com/safteinzz/sluuz.git"),
            "gitlab.com:safteinzz/sluuz"
        );
        assert_eq!(
            short_remote("https://github.com/safteinzz/sluuz"),
            "github.com:safteinzz/sluuz"
        );
    }

    #[test]
    fn a_url_loses_its_credentials_and_its_port() {
        assert_eq!(
            short_remote("https://token@github.com/o/r.git"),
            "github.com:o/r"
        );
        assert_eq!(
            short_remote("ssh://git@host.example:2222/o/r.git"),
            "host.example:o/r"
        );
    }

    #[test]
    fn a_self_hosted_path_keeps_every_segment() {
        assert_eq!(
            short_remote("https://git.example.com/team/group/sub/repo.git"),
            "git.example.com:team/group/sub/repo"
        );
    }

    #[test]
    fn a_local_remote_is_named_by_its_tail() {
        // Every repo in a tree of mirrors shares the head of this path, so the
        // end is the only part that says which one it is.
        assert_eq!(
            short_remote("/home/me/mirrors/team/crates/widget.git"),
            "…/crates/widget"
        );
        assert_eq!(short_remote("../mirror/repo.git"), "…/mirror/repo");
        // Nothing was dropped here, so there is no ellipsis to earn.
        assert_eq!(short_remote("/srv/repo.git"), "/srv/repo");
    }

    #[test]
    fn something_unparseable_comes_back_as_it_went_in() {
        assert_eq!(short_remote("weird"), "weird");
        assert_eq!(short_remote(""), "");
    }

    #[test]
    fn a_scan_from_a_subfolder_finds_the_enclosing_repo() {
        let dir = TempRepo::new("subfolder");
        let deep = dir.0.join("app").join("src");
        fs::create_dir_all(&deep).expect("subfolder");

        let found: Vec<PathBuf> = find_repos(&deep, 3)
            .iter()
            .map(|p| p.canonicalize().expect("found repo exists"))
            .collect();
        let root = dir.0.canonicalize().expect("temp repo exists");
        assert_eq!(
            found,
            [root],
            "a scan from two folders down should find the repo above"
        );
    }

    #[test]
    fn a_worktree_counts_as_a_repo() {
        // A worktree's `.git` is a file pointing back at the main repo.
        let dir = TempRepo::new("worktree");
        let repo = dir.path();
        let author = [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ];
        let mut commit = author.to_vec();
        commit.extend(["commit", "-q", "--allow-empty", "-m", "one"]);
        git_capture(repo, &commit).expect("commit");
        let wt = dir.0.join("wt");
        let wt_str = wt.to_str().expect("utf-8 temp path");
        git_capture(repo, &["worktree", "add", "-q", "-b", "side", wt_str]).expect("worktree");

        let found = find_repos(&dir.0, 3);
        assert!(
            found.contains(&wt),
            "the worktree should be listed, got {found:?}"
        );
        assert!(
            found.contains(&dir.0),
            "and so should the repo it belongs to, got {found:?}"
        );
    }

    #[test]
    fn a_box_shows_at_most_five_lines_of_git_and_no_gpg_status() {
        // what `git commit` says when the passphrase prompt is cancelled
        let said = "error: gpg failed to sign the data:\n\
            [GNUPG:] KEY_CONSIDERED 0123456789ABCDEF0123456789ABCDEF01234567 2\n\
            [GNUPG:] BEGIN_SIGNING H10\n\
            gpg: signing failed: Operation cancelled\n\
            [GNUPG:] FAILURE sign 83886179\n\
            gpg: signing failed: Operation cancelled\n\
            \n\
            fatal: failed to write commit object";
        let words = git_words(said);
        assert_eq!(
            words.lines().collect::<Vec<_>>(),
            [
                "error: gpg failed to sign the data:",
                "gpg: signing failed: Operation cancelled",
                "fatal: failed to write commit object",
            ],
            "gpg's status lines, the blank and the repeat should go, and git's last line stay"
        );

        let long: Vec<String> = (1..=9).map(|n| format!("remote: line {n}")).collect();
        let words = git_words(&long.join("\n"));
        assert_eq!(
            words.lines().count(),
            5,
            "a long complaint should be cut to five lines, got:\n{words}"
        );
    }

    #[test]
    fn a_path_typed_in_a_subdirectory_means_the_same_from_the_root() {
        let repo = TempRepo::new("root-paths");
        let root = repo.path();
        for (file, text) in [
            ("top.txt", "t"),
            ("PROD/x.txt", "x"),
            ("PROD/y.rs", "y"),
            ("PROD/deep/z.txt", "z"),
            ("other/w.rs", "w"),
        ] {
            let path = repo.0.join(file);
            fs::create_dir_all(path.parent().expect("a parent")).expect("fixture dir");
            fs::write(path, text).expect("write fixture");
        }
        let sub = format!("{root}/PROD");
        let status = |at: &str, spec: &str| {
            git_capture_raw(at, &["status", "--porcelain", "-z", "-uall", "--", spec])
                .unwrap_or_else(|| panic!("git status -- {spec} in {at}"))
        };
        let rooted = [
            format!(":(exclude){root}/top.txt"),
            format!(":!:{root}/top.txt"),
        ];
        for typed in rooted.iter().map(String::as_str).chain([
            "x.txt",
            "./deep",
            "..",
            "../other",
            "..\\other",
            "..\\other/..",
            "*.txt",
            ":!*.txt",
            ":^deep",
            ":(exclude)y.rs",
            ":(exclude,icase)Y.RS",
            ":/top.txt",
            ":(top)other",
            ":!/top.txt",
        ]) {
            let rebased = root_paths(&sub, &[typed.to_string()]).expect("a path inside the repo");
            assert_eq!(
                status(root, &rebased[0]),
                status(&sub, typed),
                "`{typed}` typed in PROD/ became `{}` at the root, which git reads differently",
                rebased[0]
            );
        }
    }

    #[test]
    fn a_path_outside_the_repo_is_refused() {
        let repo = TempRepo::new("root-paths-out");
        let sub = format!("{}/PROD", repo.path());
        fs::create_dir_all(&sub).expect("subdirectory");
        for typed in ["../../elsewhere", "/"] {
            assert!(
                root_paths(&sub, &[typed.to_string()]).is_err(),
                "`{typed}` lies outside the repo, so it should be refused, not narrowed to something inside it"
            );
        }
    }

    #[test]
    fn at_repo_root_paths_pass_through() {
        assert_eq!(rebase_path(".env", ""), ".env");
        assert_eq!(rebase_path("src/main.rs", ""), "src/main.rs");
    }

    #[test]
    fn subdir_paths_become_root_relative() {
        // `slu ilog .env` from PROD/ must look for PROD/.env, not <root>/.env.
        assert_eq!(rebase_path(".env", "PROD/"), "PROD/.env");
        assert_eq!(rebase_path("src/a.rs", "a/b/"), "a/b/src/a.rs");
    }

    #[test]
    fn dot_and_dotdot_segments_fold() {
        assert_eq!(rebase_path("./.env", "PROD/"), "PROD/.env");
        assert_eq!(rebase_path("../.env", "PROD/"), ".env");
        assert_eq!(rebase_path("../other/x", "a/b/"), "a/other/x");
    }

    #[test]
    fn absolute_paths_are_left_to_git() {
        assert_eq!(rebase_path("/tmp/x", "PROD/"), "/tmp/x");
    }
}
