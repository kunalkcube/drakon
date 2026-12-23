//! `drakon update`, and the word at the start of a session that there is a newer Drakon.
//!
//! The installer does the updating: the `install.sh` this binary was built with, which checks the download against the
//! release's SHA-256 and runs the new binary once before it takes the place of the old one.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

const RELEASES: &str = "https://github.com/kunalkcube/drakon/releases";
const INSTALLER: &str = include_str!("../../../install.sh");

type Version = [u64; 3];

/// `v1.2.3` or `1.2.3`; None for anything else, a pre-release too.
fn version(text: &str) -> Option<Version> {
    let mut parts = text.strip_prefix('v').unwrap_or(text).split('.').map(str::parse);
    let version = [parts.next()?.ok()?, parts.next()?.ok()?, parts.next()?.ok()?];
    parts.next().is_none().then_some(version)
}

fn text([major, minor, patch]: Version) -> String {
    format!("{major}.{minor}.{patch}")
}

/// The releases page; `DRAKON_RELEASES_URL` names another, for a mirror or a test.
fn releases() -> String {
    std::env::var("DRAKON_RELEASES_URL")
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| RELEASES.into())
}

/// The latest release. `/latest` redirects to its page, whose address ends in its tag: no API, no limit on asking.
async fn latest() -> Result<Version, String> {
    let page = releases();
    let mut url = format!("{page}/latest");
    // A renamed repository is one redirect more.
    for _ in 0..4 {
        let client = drakon_runtime::providers::ReqwestTransport::client_for(&url);
        // Asking again soon does better on a bad network than waiting long for one answer.
        let mut tries = 1;
        let reply = loop {
            match client.head(&url).timeout(Duration::from_secs(5)).send().await {
                Ok(reply) => break reply,
                Err(_) if tries < 4 => tries += 1,
                Err(_) => {
                    return Err(format!(
                        "{page} does not answer. Check the connection, or try again later."
                    ))
                }
            }
        };
        let Some(next) = reply.headers().get("location").and_then(|to| to.to_str().ok()) else {
            break;
        };
        if let Some((_, tag)) = next.split_once("/releases/tag/") {
            return version(tag).ok_or_else(|| format!("the latest release at {page} has no version number."));
        }
        url = next.to_owned();
    }
    Err(format!("there is no release at {page}."))
}

/// Whether this binary is where cargo built it, in `target/<profile>` or `target/<triple>/<profile>`.
fn in_checkout(exe: &Path) -> bool {
    exe.ancestors()
        .skip(2)
        .take(2)
        .any(|dir| dir.join("CACHEDIR.TAG").is_file())
}

/// Whether this is a development build, which does not check for updates or prices by itself.
#[cfg(feature = "tui")]
pub fn is_checkout_build() -> bool {
    std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .map_or(true, |exe| in_checkout(&exe))
}

/// `drakon update`.
pub async fn cmd_update() -> i32 {
    let now = drakon_runtime::VERSION;
    let exe = match std::env::current_exe().and_then(|exe| exe.canonicalize()) {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("Could not find the installed Drakon: {err}");
            return 1;
        }
    };
    if in_checkout(&exe) {
        println!(
            "Drakon {now} runs from a source checkout ({}); update it with `git pull` and `cargo build --release`.",
            exe.display()
        );
        return 0;
    }
    let latest = match latest().await {
        Ok(latest) => latest,
        Err(problem) => {
            eprintln!("Could not look for an update: {problem}");
            return 1;
        }
    };
    if Some(latest) <= version(now) {
        println!("Drakon {now} is up to date.");
        return 0;
    }
    let (Some(dir), Some("drakon")) = (exe.parent(), exe.file_name().and_then(|name| name.to_str())) else {
        eprintln!(
            "Drakon {} is out, but {} is not named drakon; install it again by hand.",
            text(latest),
            exe.display()
        );
        return 1;
    };
    let tag = format!("v{}", text(latest));
    println!("Updating Drakon {now} to {}", text(latest));
    let mut installer = Command::new("sh");
    installer
        .args(["-c", INSTALLER])
        .env("DRAKON_INSTALL_DIR", dir)
        .env("DRAKON_VERSION", &tag);
    if std::env::var_os("DRAKON_DOWNLOAD_BASE").is_none() {
        installer.env("DRAKON_DOWNLOAD_BASE", format!("{}/download/{tag}", releases()));
    }
    match installer.status() {
        Ok(status) if status.success() => {
            println!("What is new: {}/tag/{tag}", releases());
            println!("A Drakon that is open goes on as the old version until you start it again.");
            0
        }
        Ok(_) => {
            eprintln!("Drakon was not updated; {} is as it was.", exe.display());
            1
        }
        Err(err) => {
            eprintln!("Could not run the installer: {err}");
            1
        }
    }
}

/// What to tell the person at the start of a session when there is a newer release. The releases page is asked at most
/// once a day, and never by a build in its checkout or with `"update_check": false` in the config.
#[cfg(feature = "tui")]
pub async fn notice() -> Option<String> {
    use drakon_core::home::{atomic_write_json, drakon_home, epoch_secs, read_json};
    use serde_json::{json, Value};

    let off = drakon_core::session::load_settings().get("update_check") == Some(&Value::Bool(false));
    if off || is_checkout_build() {
        return None;
    }
    let path = drakon_home().join("update.json");
    let found = read_json(&path).unwrap_or_default();
    let age = epoch_secs() - found["checked"].as_f64().unwrap_or(0.0);
    let latest = if (0.0..86_400.0).contains(&age) {
        version(found["latest"].as_str()?)?
    } else {
        let latest = latest().await.ok()?;
        let _ = atomic_write_json(&path, &json!({"checked": epoch_secs() as u64, "latest": text(latest)}));
        latest
    };
    let now = drakon_runtime::VERSION;
    (Some(latest) > version(now)).then(|| {
        format!(
            "Drakon {} is out; this is {now}. To update, run: drakon update",
            text(latest)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_compared_as_numbers() {
        assert_eq!(version("v1.2.3"), Some([1, 2, 3]));
        assert!(version("0.10.0") > version("v0.9.9"));
        for odd in ["", "v1.2", "1.2.3.4", "1.2.3-rc.1", "nightly", "1.2.x"] {
            assert_eq!(version(odd), None, "{odd}");
        }
        assert!(version(drakon_runtime::VERSION).is_some(), "this one is understood");
    }

    #[test]
    fn a_build_is_told_from_an_installed_binary() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("target/release")).unwrap();
        std::fs::write(root.path().join("target/CACHEDIR.TAG"), "").unwrap();
        for (exe, built) in [
            ("target/release/drakon", true),
            ("target/x86_64-apple-darwin/release/drakon", true),
            (".local/bin/drakon", false),
            ("target/tmp/a/bin/drakon", false),
        ] {
            assert_eq!(in_checkout(&root.path().join(exe)), built, "{exe}");
        }
    }
}
