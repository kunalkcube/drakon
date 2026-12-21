//! `drakon update` against a release served on this machine: the real binary, the real installer.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};

/// What stands in for a newer Drakon: the installer only runs it to ask for its version.
const NEWER: &str = "#!/bin/sh\necho drakon 9.8.7\n";

fn sh(dir: &Path, script: &str) {
    let done = Command::new("sh")
        .arg("-ec")
        .arg(script)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(done.success(), "{script}");
}

/// Serve `dir` as the releases page: `/latest` leads to the page of `tag`, or to none.
fn serve(dir: &Path, tag: Option<&'static str>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (dir, base) = (dir.to_owned(), url.clone());
    std::thread::spawn(move || {
        // The first connection is lost, as on a bad network.
        for stream in listener.incoming().skip(1) {
            let _ = answer(&stream.unwrap(), &dir, &base, tag);
        }
    });
    url
}

fn answer(mut stream: &TcpStream, dir: &Path, base: &str, tag: Option<&str>) -> std::io::Result<()> {
    let mut lines = BufReader::new(stream).lines();
    let request = lines.next().unwrap()?;
    while lines.next().is_some_and(|line| line.is_ok_and(|line| !line.is_empty())) {}
    let path = request.split(' ').nth(1).unwrap_or_default();
    if let (Some(_), "/latest") = (tag, path) {
        // GitHub sends a renamed repository to its new address first.
        return write!(
            stream,
            "HTTP/1.1 301 Moved\r\nLocation: {base}/new/latest\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    }
    if let (Some(tag), "/new/latest") = (tag, path) {
        return write!(stream, "HTTP/1.1 302 Found\r\nLocation: {base}/releases/tag/{tag}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
    match std::fs::read(dir.join(path.trim_start_matches('/'))) {
        Ok(body) => {
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )?;
            stream.write_all(&body)
        }
        Err(_) => write!(
            stream,
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    }
}

/// An installed Drakon and a release to update it to.
struct Installed {
    root: tempfile::TempDir,
}

impl Installed {
    fn new() -> Self {
        // Beside the build, so that the binary, a large file, is linked and not copied.
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        std::fs::create_dir(root.path().join("bin")).unwrap();
        std::fs::hard_link(env!("CARGO_BIN_EXE_drakon"), root.path().join("bin/drakon")).unwrap();
        std::fs::create_dir_all(root.path().join("download/v9.8.7/drakon-9.8.7")).unwrap();
        let release = root.path().join("download/v9.8.7");
        std::fs::write(release.join("drakon-9.8.7/drakon"), NEWER).unwrap();
        sh(
            &release,
            "chmod 755 drakon-9.8.7/drakon
             for t in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu x86_64-apple-darwin aarch64-apple-darwin; do
                 tar -czf drakon-$t.tar.gz drakon-9.8.7
             done
             { sha256sum drakon-*.tar.gz 2>/dev/null || shasum -a 256 drakon-*.tar.gz; } > SHA256SUMS",
        );
        Self { root }
    }

    fn run(&self, releases: &str, arg: &str) -> Output {
        Command::new(self.root.path().join("bin/drakon"))
            .arg(arg)
            .env("DRAKON_HOME", self.root.path().join("home"))
            .env("DRAKON_RELEASES_URL", releases)
            .env_remove("DRAKON_DOWNLOAD_BASE")
            .output()
            .unwrap()
    }

    fn version(&self) -> String {
        String::from_utf8(self.run("", "--version").stdout)
            .unwrap()
            .trim()
            .to_owned()
    }
}

fn said(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr)
}

#[test]
fn a_newer_release_replaces_the_binary() {
    let drakon = Installed::new();
    let before = drakon.version();
    assert_ne!(before, "drakon 9.8.7");
    let done = drakon.run(&serve(drakon.root.path(), Some("v9.8.7")), "update");
    assert!(done.status.success(), "{}", said(&done));
    assert!(said(&done).contains("9.8.7"), "{}", said(&done));
    assert_eq!(drakon.version(), "drakon 9.8.7");
}

#[test]
fn a_download_that_is_not_the_release_changes_nothing() {
    let drakon = Installed::new();
    let before = drakon.version();
    sh(
        &drakon.root.path().join("download/v9.8.7"),
        "for f in drakon-*.tar.gz; do echo tampered >> $f; done",
    );
    let done = drakon.run(&serve(drakon.root.path(), Some("v9.8.7")), "update");
    assert_eq!(done.status.code(), Some(1), "{}", said(&done));
    assert!(said(&done).contains("checksum mismatch"), "{}", said(&done));
    assert_eq!(drakon.version(), before);
}

#[test]
fn without_a_newer_release_there_is_nothing_to_do() {
    let drakon = Installed::new();
    let before = drakon.version();
    for (tag, code, words) in [
        (Some(concat!("v", env!("CARGO_PKG_VERSION"))), 0, "up to date"),
        (Some("v0.0.1"), 0, "up to date"),
        (Some("nightly"), 1, "Could not"),
        (None, 1, "Could not"),
    ] {
        let done = drakon.run(&serve(drakon.root.path(), tag), "update");
        assert_eq!(done.status.code(), Some(code), "{tag:?}: {}", said(&done));
        assert!(said(&done).contains(words), "{tag:?}: {}", said(&done));
        assert_eq!(drakon.version(), before);
    }
}
