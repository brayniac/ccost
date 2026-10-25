//! Mapping a record's working directory to the git repository it was in.
//!
//! The `.git` entry and the repository config are read as files; no `git`
//! process is run, since `cwd` comes from untrusted records and running git
//! in a directory honours that directory's config.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Largest `.git` file, `commondir` file or config file read.
const MAX_READ: u64 = 1 << 20;

/// Remotes preferred when naming a repository, in order. A fork usually
/// has the project it was forked from as `upstream`.
const PREFERRED_REMOTES: [&str; 2] = ["upstream", "origin"];

/// The row key for `--by repo`.
///
/// - `owner/repo` for a GitHub remote;
/// - `host/path` for another hosted remote, without credentials or port;
/// - `(local) <root>` for a repository with no usable remote;
/// - `(no repo) <cwd>` when no ancestor of `cwd` holds a `.git`.
///
/// `cwd` need not exist: a removed worktree resolves through the nearest
/// ancestor that holds a `.git`.
pub fn key(cwd: &str) -> String {
    let path = Path::new(cwd);
    if !path.is_absolute() {
        return format!("(no repo) {cwd}");
    }
    match find(path) {
        Some(Repo { root, remote }) => match remote.as_deref().map(display_remote) {
            Some(d) if !d.is_empty() => d,
            _ => format!("(local) {}", root.display()),
        },
        None => format!("(no repo) {cwd}"),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Repo {
    /// The main working tree, or the repository directory of a bare
    /// repository; linked worktrees resolve to the repository they belong
    /// to.
    root: PathBuf,
    /// URL of the preferred remote.
    remote: Option<String>,
}

fn find(cwd: &Path) -> Option<Repo> {
    for dir in cwd.ancestors() {
        let dotgit = dir.join(".git");
        let Ok(meta) = std::fs::metadata(&dotgit) else {
            continue;
        };
        let gitdir = if meta.is_dir() {
            dotgit
        } else if meta.is_file() {
            // A worktree or submodule: `gitdir: <path>`, relative to `dir`.
            // An unreadable or malformed file is skipped like a missing one.
            let text = read_bounded(&dotgit);
            let Some(target) = text
                .as_deref()
                .and_then(|t| t.lines().next()?.strip_prefix("gitdir:"))
            else {
                continue;
            };
            dir.join(target.trim())
        } else {
            continue;
        };
        // A linked worktree's gitdir names the shared directory in
        // `commondir`, relative to the gitdir. That directory is `.git` in
        // the main checkout, or the repository itself when it is bare.
        let commondir = read_bounded(&gitdir.join("commondir"));
        let linked = commondir.is_some();
        let common = match commondir {
            Some(c) => normalize(&gitdir.join(c.trim())),
            None => gitdir,
        };
        let root = match common.parent() {
            _ if !linked => dir.to_path_buf(),
            Some(p) if common.file_name().is_some_and(|n| n == ".git") => p.to_path_buf(),
            _ => common.clone(),
        };
        let remote = read_bounded(&common.join("config")).and_then(|c| preferred_remote(&c));
        return Some(Repo { root, remote });
    }
    None
}

/// Read a regular file of at most [`MAX_READ`] bytes. Anything else (a
/// FIFO, a directory, a larger file) reads as absent.
fn read_bounded(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_READ {
        return None;
    }
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(MAX_READ)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// Drop `.` and `..` components without touching the filesystem, so
/// `<repo>/.git/worktrees/x/../..` prints as `<repo>/.git`.
fn normalize(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// The `url` of the first of [`PREFERRED_REMOTES`] present in a git config,
/// else of the remote whose name sorts first. `include`, `insteadOf` and
/// the legacy `[remote.<name>]` header are not followed.
fn preferred_remote(config: &str) -> Option<String> {
    let mut remotes: Vec<(String, String)> = Vec::new();
    let mut current: Option<String> = None;
    for line in config.lines() {
        let line = line.trim();
        if let Some(header) = line.strip_prefix('[') {
            let header = header.split(']').next().unwrap_or("");
            current = header
                .split_once(char::is_whitespace)
                .and_then(|(s, name)| {
                    let name = name.trim().strip_prefix('"')?.strip_suffix('"')?;
                    s.eq_ignore_ascii_case("remote").then(|| name.to_string())
                });
            continue;
        }
        let Some(name) = &current else { continue };
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("url") && !remotes.iter().any(|(n, _)| n == name) {
            remotes.push((name.clone(), config_value(v)));
        }
    }
    for p in PREFERRED_REMOTES {
        if let Some((_, url)) = remotes.iter().find(|(n, _)| n == p) {
            return Some(url.clone());
        }
    }
    remotes.sort();
    remotes.into_iter().next().map(|(_, url)| url)
}

/// A config value: a quoted string, or text up to an inline comment.
fn config_value(v: &str) -> String {
    let v = v.trim();
    if let Some(rest) = v.strip_prefix('"') {
        return rest.split('"').next().unwrap_or("").to_string();
    }
    v.split(['#', ';']).next().unwrap_or("").trim().to_string()
}

/// `owner/repo` for GitHub, `host/path` otherwise, or empty when nothing
/// is left to show. Everything up to the last `@` is dropped, as are the
/// port, a query or fragment, and a trailing `.git`, so no credential form
/// is printed even in a malformed URL. A local path is returned without the
/// suffix.
fn display_remote(url: &str) -> String {
    let url = url.split(['?', '#']).next().unwrap_or("");
    let (host, path) = if let Some((_, rest)) = url.split_once("://") {
        // scheme://[user[:pass]@]host[:port]/path
        let rest = rest.rsplit('@').next().unwrap_or(rest);
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        (host_of(authority), path)
    } else {
        let rest = url.rsplit('@').next().unwrap_or(url);
        match rest
            .split_once(':')
            .filter(|(a, _)| !a.contains('/') && !a.is_empty())
        {
            // scp-like: [user@]host:path
            Some((host, path)) => (host, path),
            None => return trim_path(rest).to_string(),
        }
    };
    let path = trim_path(path.trim_start_matches('/'));
    if host.is_empty() {
        // file:///path
        return format!("/{path}");
    }
    if host.eq_ignore_ascii_case("github.com") {
        path.to_string()
    } else if path.is_empty() {
        host.to_string()
    } else {
        format!("{host}/{path}")
    }
}

/// The host of `host[:port]` or `[v6addr][:port]`.
fn host_of(authority: &str) -> &str {
    if authority.starts_with('[') {
        return authority.split_inclusive(']').next().unwrap_or(authority);
    }
    authority.split(':').next().unwrap_or(authority)
}

fn trim_path(p: &str) -> &str {
    let p = p.trim_end_matches('/');
    p.strip_suffix(".git").unwrap_or(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_urls_display_without_credentials_port_or_suffix() {
        for (url, want) in [
            ("git@github.com:brayniac/ccost.git", "brayniac/ccost"),
            ("git@github.com:brayniac/ccost", "brayniac/ccost"),
            (
                "https://github.com/iopsystems/rezolus",
                "iopsystems/rezolus",
            ),
            ("https://github.com/brayniac/infra.git/", "brayniac/infra"),
            ("https://user:ghp_secret@github.com/o/r.git", "o/r"),
            ("ssh://git@github.com:22/o/r.git", "o/r"),
            (
                "https://gitlab.com/group/sub/r.git",
                "gitlab.com/group/sub/r",
            ),
            ("file:///srv/git/r.git", "/srv/git/r"),
            ("/srv/git/r.git", "/srv/git/r"),
            ("https://user:pa/ss@host.com/o/r", "host.com/o/r"),
            ("user:tok3n@host.com:o/r", "host.com/o/r"),
            ("https://host.com/o/r?token=abc", "host.com/o/r"),
            ("ssh://git@[::1]:22/o/r.git", "[::1]/o/r"),
            ("user@host", "host"),
            ("https://tok@github.com", ""),
        ] {
            assert_eq!(display_remote(url), want, "{url}");
        }
    }

    #[test]
    fn upstream_is_preferred_over_origin_then_first_by_name() {
        let c = r#"
[core]
	url = not-a-remote
[remote "origin"]
	url = git@github.com:brayniac/rezolus
	fetch = +refs/heads/*:refs/remotes/origin/*
[remote "upstream"]
	url = "https://github.com/iopsystems/rezolus" ; comment
"#;
        assert_eq!(
            preferred_remote(c).as_deref(),
            Some("https://github.com/iopsystems/rezolus")
        );
        let c = "[remote \"origin\"]\nurl = a # comment\n";
        assert_eq!(preferred_remote(c).as_deref(), Some("a"));
        let c = "[remote \"zeta\"]\nurl = z\n[remote \"brayniac\"]\nurl = b\n";
        assert_eq!(preferred_remote(c).as_deref(), Some("b"));
        assert_eq!(preferred_remote("[core]\nbare = false\n"), None);
    }

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn worktrees_and_removed_directories_resolve_to_the_main_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("ws/proj");
        write(
            &repo.join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:o/proj.git\n",
        );
        // A linked worktree outside the repository.
        let wt = tmp.path().join("ws/proj-wt");
        let wt_gitdir = repo.join(".git/worktrees/proj-wt");
        write(
            &wt.join(".git"),
            &format!("gitdir: {}\n", wt_gitdir.display()),
        );
        write(&wt_gitdir.join("commondir"), "../..\n");

        let s = |p: PathBuf| p.to_string_lossy().into_owned();
        assert_eq!(key(&s(repo.join("src/deep"))), "o/proj");
        assert_eq!(key(&s(wt.join("src"))), "o/proj");
        // Removed worktree inside the repository.
        assert_eq!(key(&s(repo.join(".claude/worktrees/agent-x"))), "o/proj");

        let local = tmp.path().join("ws/local");
        std::fs::create_dir_all(local.join(".git")).unwrap();
        assert_eq!(
            key(&s(local.join("sub"))),
            format!("(local) {}", local.display())
        );
        let local_wt = tmp.path().join("ws/local-wt");
        let local_wt_gitdir = local.join(".git/worktrees/local-wt");
        write(
            &local_wt.join(".git"),
            &format!("gitdir: {}\n", local_wt_gitdir.display()),
        );
        write(&local_wt_gitdir.join("commondir"), "../..\n");
        assert_eq!(key(&s(local_wt)), format!("(local) {}", local.display()));

        // A malformed `.git` file is skipped, so the repository above it
        // is found.
        write(&repo.join("vendor/x/.git"), "hello\n");
        assert_eq!(key(&s(repo.join("vendor/x"))), "o/proj");

        // A worktree of a bare repository without a remote.
        let bare_repo = tmp.path().join("ws/b.git");
        std::fs::create_dir_all(&bare_repo).unwrap();
        let bwt = tmp.path().join("ws/b-wt");
        let bwt_gitdir = bare_repo.join("worktrees/b-wt");
        write(
            &bwt.join(".git"),
            &format!("gitdir: {}\n", bwt_gitdir.display()),
        );
        write(&bwt_gitdir.join("commondir"), "../..\n");
        assert_eq!(key(&s(bwt)), format!("(local) {}", bare_repo.display()));

        let bare = tmp.path().join("elsewhere");
        assert_eq!(
            key(&s(bare.clone())),
            format!("(no repo) {}", bare.display())
        );
        assert_eq!(key("relative/path"), "(no repo) relative/path");
    }
}
