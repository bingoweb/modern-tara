//! Helpers more than one test crate uses (`mod common;`).

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

/// Runs git in `dir` with `input` on stdin; its trimmed stdout.
pub fn git_stdin(dir: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = Command::new("git")
        .args(["-c", "user.name=modern-tara-test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("git");
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Commits HEAD's top-level entries plus `files` (`(name, content)`, no
/// folders) on top of HEAD without the index, so a name this OS cannot hold
/// (`a:b.py` on Windows, where git refuses it in the index) gets in as a tree
/// from another OS would bring it; the branch moves there. Returns the commit.
pub fn commit_tree(dir: &Path, message: &str, files: &[(&str, &[u8])]) -> String {
    // -z: names as they are, each entry ended by NUL.
    let mut entries = git_stdin(dir, &["ls-tree", "-z", "HEAD"], b"");
    for (name, content) in files {
        assert!(!name.contains('/'), "{name}: top-level names only");
        let blob = git_stdin(dir, &["hash-object", "-w", "--stdin"], content);
        write!(entries, "100644 blob {blob}\t{name}\0").unwrap();
    }
    let tree = git_stdin(dir, &["mktree", "-z"], entries.as_bytes());
    let commit = git_stdin(dir, &["commit-tree", "-p", "HEAD", "-m", message, &tree], b"");
    git_stdin(dir, &["update-ref", "HEAD", &commit], b"");
    commit
}
