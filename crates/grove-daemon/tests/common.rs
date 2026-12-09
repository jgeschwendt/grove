//! Helpers the integration modules share: each compiles once, into the one test binary.
#![cfg(test)]

use std::fs;
use std::path::Path;

use grove_ops::testfix;
use tempfile::TempDir;

/// The client every module reaches its daemon with: every connection goes to the
/// daemon's socket, so a URL's host is only its `Host` header, `localhost`.
pub fn client(socket: &Path) -> reqwest::Client {
    reqwest::Client::builder()
        .unix_socket(socket)
        .build()
        .unwrap()
}

/// `path` on the daemon, for a [`client`]: its socket decides where the request goes.
pub fn url(path: &str) -> String {
    format!("http://localhost{path}")
}

/// A commit on `repo`'s current branch adding `file`, so a sync has something to fast-forward to.
pub fn commit(repo: &Path, file: &str) {
    fs::write(repo.join(file), file).unwrap();
    let id = ["-c", "user.email=t@grove", "-c", "user.name=grove"];
    testfix::git(repo, &[&id[..], &["add", "."]].concat());
    testfix::git(repo, &[&id[..], &["commit", "-q", "-m", file]].concat());
}

/// Move the fixture's source repo one commit ahead of the clone taken from it, so a
/// sync has something to fast-forward onto. The source lives in the caller's own
/// scratch, so this touches nothing outside the test.
pub fn commit_ahead(tmp: &TempDir) {
    let src = tmp.path().join("src");
    fs::write(src.join("AHEAD.md"), "ahead").unwrap();
    let id = ["-c", "user.email=t@grove", "-c", "user.name=grove"];
    testfix::git(&src, &[&id[..], &["add", "."]].concat());
    testfix::git(&src, &[&id[..], &["commit", "-q", "-m", "ahead"]].concat());
}
