//! User inputs that stand in the message until it is sent: pasted text blocks, pasted image paths, clipboard
//! images, and `[Image #n]` placeholders, matching `crates/drakon-tui`'s `Interactive` attachment handling.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine;
use drakon_core::attachments::{self, IMAGES_MAX};
use drakon_core::inputs;
use drakon_core::session;
use serde_json::{json, Value};

const CLIPBOARD_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_millis(1000);

/// Lines in pasted text as an editor counts them: a newline at the end starts no line of its own.
pub fn paste_lines(data: &str) -> usize {
    let trimmed = data.trim_end_matches('\n');
    trimmed.matches('\n').count() + 1
}

/// `Path.home()` shortening: `~/...` when under the home directory.
pub fn short_path(path: &Path) -> String {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    if !home.is_empty() {
        if let Ok(rest) = path.strip_prefix(Path::new(&home)) {
            return if rest.as_os_str().is_empty() {
                "~".into()
            } else {
                format!("~/{}", rest.to_string_lossy().replace('\\', "/"))
            };
        }
    }
    path.to_string_lossy().into_owned()
}

fn image_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\[Image #(\d+)\]").expect("valid pattern"))
}

fn paste_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\[Pasted text #(\d+) \+(\d+) lines\]").expect("valid pattern"))
}

/// Run a short-lived clipboard helper with process-group isolation, bounded output, and a hard timeout.
fn run_clipboard_cmd(cmd: std::process::Command, timeout: Duration) -> Option<Vec<u8>> {
    let ran = drakon_core::process::run(cmd, timeout).ok()?;
    ran.success().then_some(ran.stdout)
}

/// Base64 of `data` (STANDARD alphabet, padded), so an attachment becomes a data URL.
pub fn base64_encode(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// An input image part for `data`, or None when it is not a png/jpeg/gif/webp image.
pub fn image_part(data: &[u8]) -> Option<Value> {
    let mime = attachments::image_mime(data);
    if mime.is_empty() {
        return None;
    }
    Some(json!({
        "type": "input_image",
        "image_url": format!("data:{mime};base64,{}", base64_encode(data)),
        "detail": "auto"
    }))
}

/// Decode the first matching `--type image/png` output from `xclip -t TARGETS -o` / `wl-paste --list-types`.
pub fn clipboard_has_png(targets: &str) -> bool {
    targets.split_whitespace().any(|t| t == "image/png")
}

/// The image on the clipboard as PNG bytes, or None (macOS uses `osascript`; Linux `wl-paste` or `xclip`).
pub fn clipboard_image() -> Option<Vec<u8>> {
    if cfg!(target_os = "macos") {
        return clipboard_image_macos();
    }
    clipboard_image_linux()
}

fn clipboard_image_macos() -> Option<Vec<u8>> {
    use std::process::Command;
    let dir = tempfile::tempdir().ok()?;
    for (class, name) in [("PNGf", "clip.png"), ("TIFF", "clip.tiff")] {
        let path = dir.path().join(name);
        let _ = std::fs::remove_file(&path);
        let script = format!(
            "on run argv\nset f to (open for access POSIX file (item 1 of argv) with write permission)\ntry\nwrite (the clipboard as «class {class}») to f\nend try\nclose access f\nend run"
        );
        let mut cmd = Command::new("osascript");
        cmd.args(["-e", &script, "--"]).arg(&path);
        let _ = run_clipboard_cmd(cmd, CLIPBOARD_READ_TIMEOUT);
        if path.metadata().map(|m| m.len() > 0).unwrap_or(false) {
            let source = if class == "TIFF" {
                let png = dir.path().join("clip.png");
                let mut sips = Command::new("sips");
                sips.args(["-s", "format", "png"]).arg(&path).arg("--out").arg(&png);
                let _ = run_clipboard_cmd(sips, CLIPBOARD_READ_TIMEOUT);
                png
            } else {
                path
            };
            let data = std::fs::read(&source).ok();
            return data.filter(|d| !d.is_empty());
        }
    }
    None
}

fn clipboard_image_linux() -> Option<Vec<u8>> {
    use std::process::Command;
    let wayland = std::env::var("WAYLAND_DISPLAY").map(|v| !v.is_empty()).unwrap_or(false);
    if wayland && drakon_core::process::which("wl-paste").is_some() {
        let mut list = Command::new("wl-paste");
        list.arg("--list-types");
        if let Some(types) = run_clipboard_cmd(list, CLIPBOARD_PROBE_TIMEOUT) {
            let text = String::from_utf8_lossy(&types);
            if clipboard_has_png(&text) {
                let mut read = Command::new("wl-paste");
                read.args(["--type", "image/png"]);
                if let Some(out) = run_clipboard_cmd(read, CLIPBOARD_READ_TIMEOUT) {
                    if !out.is_empty() {
                        return Some(out);
                    }
                }
            }
        }
    }
    if drakon_core::process::which("xclip").is_some() {
        let mut list = Command::new("xclip");
        list.args(["-selection", "clipboard", "-t", "TARGETS", "-o"]);
        if let Some(targets) = run_clipboard_cmd(list, CLIPBOARD_PROBE_TIMEOUT) {
            let text = String::from_utf8_lossy(&targets);
            if clipboard_has_png(&text) {
                let mut read = Command::new("xclip");
                read.args(["-selection", "clipboard", "-t", "image/png", "-o"]);
                if let Some(out) = run_clipboard_cmd(read, CLIPBOARD_READ_TIMEOUT) {
                    if !out.is_empty() {
                        return Some(out);
                    }
                }
            }
        }
    }
    None
}

/// What composing a message produced: the expanded text, the images in order, the attachment labels shown under
/// the user's message, and any problems to warn about.
#[derive(Clone, Debug, Default)]
pub struct Composed {
    pub text: String,
    pub images: Vec<(String, Vec<u8>)>,
    pub labels: Vec<String>,
    pub problems: Vec<String>,
}

/// Collapsed pastes and images from this session: `[Pasted text #n +N lines]` and `[Image #n]` placeholders
/// expand when the message is sent, exactly as in `crates/drakon-tui`.
#[derive(Clone, Debug, Default)]
pub struct Composer {
    pub images: BTreeMap<usize, (String, Vec<u8>)>,
    pub image_paths: BTreeMap<usize, String>,
    pub pastes: BTreeMap<usize, String>,
}

impl Composer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn forget_inputs(&mut self) {
        self.images.clear();
        self.image_paths.clear();
        self.pastes.clear();
    }

    /// Prepare and store an image, returning its placeholder token or the flash message on failure.
    pub fn add_image(&mut self, data: Vec<u8>, label: &str, budget: usize) -> Result<String, String> {
        let prepared =
            attachments::prepare(&data, budget).map_err(|err| format!("{label} was not attached ({err})"))?;
        let n = self.images.len() + 1;
        self.images.insert(n, (label.to_string(), prepared));
        Ok(format!("[Image #{n}]"))
    }

    pub fn expand_pastes(&self, text: &str) -> String {
        paste_re()
            .replace_all(text, |caps: &regex::Captures| {
                let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
                let n = caps.get(1).and_then(|m| m.as_str().parse::<usize>().ok());
                let lines = caps.get(2).and_then(|m| m.as_str().parse::<usize>().ok());
                match (n, lines) {
                    (Some(n), Some(lines)) => match self.pastes.get(&n) {
                        Some(body) if paste_lines(body) == lines => body.clone(),
                        _ => full.to_string(),
                    },
                    _ => full.to_string(),
                }
            })
            .into_owned()
    }

    /// What ↑ brings back of a sent message: pasted text whole, an image file by its path (it attaches again);
    /// a clipboard image, which nothing can bring back, is left out. Literal `[Image #n]` that is not an active
    /// attachment or sits inside an expanded paste is left untouched.
    pub fn for_history(&self, text: &str) -> String {
        let without_images = image_re()
            .replace_all(text, |caps: &regex::Captures| {
                let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
                let n = caps.get(1).and_then(|m| m.as_str().parse::<usize>().ok());
                match n {
                    Some(n) if self.images.contains_key(&n) => self
                        .image_paths
                        .get(&n)
                        .map(|path| session::shell_quote(path))
                        .unwrap_or_default(),
                    _ => full.to_string(),
                }
            })
            .into_owned();
        self.expand_pastes(&without_images)
    }

    /// Ctrl-V: the clipboard image as a placeholder token, or the flash explaining there is none.
    pub fn paste_image(&mut self, budget: usize) -> Result<String, String> {
        let Some(data) = clipboard_image() else {
            let hint = if cfg!(target_os = "macos") {
                "No image on the clipboard (Cmd+V pastes text)"
            } else {
                "No image on the clipboard (Ctrl+Shift+V pastes text)"
            };
            return Err(hint.to_string());
        };
        match self.add_image(data, "clipboard", budget) {
            Ok(token) => Ok(format!("{token} ")),
            Err(err) => Err(err),
        }
    }

    /// A bracketed paste: an image dragged in becomes `[Image #n] `, long text becomes `[Pasted text #n +N lines] `,
    /// and ordinary text goes in as it came. The second return value is a flash for an image that failed.
    pub fn on_paste(&mut self, data: &str, cwd: Option<&Path>, budget: usize) -> (String, Option<String>) {
        let mut flash = None;
        if let Some(cwd) = cwd {
            if let Some(path) = inputs::image_path(data, cwd) {
                let label = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "image".to_string());
                match attachments::read(&path) {
                    Ok(bytes) => match self.add_image(bytes, &label, budget) {
                        Ok(token) => {
                            self.image_paths
                                .insert(self.images.len(), path.to_string_lossy().into_owned());
                            return (format!("{token} "), None);
                        }
                        Err(err) => flash = Some(err),
                    },
                    Err(err) => flash = Some(format!("{label} was not attached ({err})")),
                }
            }
        }
        let lines = paste_lines(data);
        if data.chars().count() > 1500 || lines > 20 {
            let n = self.pastes.len() + 1;
            self.pastes.insert(n, data.to_string());
            return (format!("[Pasted text #{n} +{lines} lines] "), flash);
        }
        (data.to_string(), flash)
    }

    /// What the model receives: pasted text expanded, `[Image #n]` and named image files attached.
    pub fn compose(&self, text: &str, cwd: Option<&Path>, budget: usize) -> Composed {
        let expanded = self.expand_pastes(text);
        let mut images: Vec<(String, Vec<u8>)> = Vec::new();
        let mut labels: Vec<String> = Vec::new();
        let mut problems: Vec<String> = Vec::new();
        let mut seen: BTreeSet<usize> = BTreeSet::new();
        // Scan pre-expansion `text` so literal `[Image #n]` inside expanded pastes is not attached.
        for caps in image_re().captures_iter(text) {
            let Some(n) = caps.get(1).and_then(|m| m.as_str().parse::<usize>().ok()) else {
                continue;
            };
            if !seen.insert(n) {
                continue;
            }
            let Some((label, data)) = self.images.get(&n) else {
                continue;
            };
            if images.len() >= IMAGES_MAX {
                problems.push(format!("Only {IMAGES_MAX} images can be attached per message."));
                return Composed {
                    text: expanded,
                    images,
                    labels,
                    problems,
                };
            }
            let prepared = if data.len() <= budget {
                Ok(data.clone())
            } else {
                attachments::prepare(data, budget)
            };
            match prepared {
                Ok(prepared) => {
                    labels.push(format!(
                        "[Image #{n}] {label} · {}",
                        crate::ui::size_text(prepared.len())
                    ));
                    images.push((label.clone(), prepared));
                }
                Err(err) => problems.push(format!("{label} was not attached ({err})")),
            }
        }
        if let Some(cwd) = cwd {
            let (found, notes) = inputs::find_images(&expanded, cwd, budget, IMAGES_MAX.saturating_sub(images.len()));
            problems.extend(notes);
            for (path, data) in found {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned());
                labels.push(format!("{} · {}", short_path(&path), crate::ui::size_text(data.len())));
                images.push((name, data));
            }
        }
        Composed {
            text: expanded,
            images,
            labels,
            problems,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A real 1x1 transparent PNG, so attachments::prepare accepts it as an image.
    const PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00,
        0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d,
        0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn paste_lines_counts_as_an_editor_does() {
        assert_eq!(paste_lines("a\nb\n"), 2);
        assert_eq!(paste_lines("a\nb"), 2);
        assert_eq!(paste_lines("one"), 1);
        assert_eq!(paste_lines(""), 1);
    }

    #[test]
    fn image_part_is_a_data_url_for_supported_images_and_none_otherwise() {
        let part = image_part(PNG).unwrap();
        assert_eq!(part["type"], "input_image");
        assert_eq!(part["detail"], "auto");
        assert!(part["image_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
        assert!(image_part(b"hello").is_none());
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"a"), "YQ==");
    }

    #[test]
    fn clipboard_targets_are_matched_by_token() {
        assert!(clipboard_has_png("image/png\ntext/plain\n"));
        assert!(!clipboard_has_png("text/plain image/png2"));
    }

    #[test]
    fn pasted_text_and_images_become_placeholders_that_expand_when_sent() {
        let dir = tempfile::tempdir().unwrap();
        let shot = dir.path().join("shot.png");
        std::fs::write(&shot, PNG).unwrap();
        let mut composer = Composer::new();
        let long = (0..30).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let (token, flash) = composer.on_paste(&long, Some(dir.path()), attachments::OUTPUT_MAX);
        assert!(flash.is_none());
        assert_eq!(token, "[Pasted text #1 +30 lines] ");
        let (short, _) = composer.on_paste("short paste", Some(dir.path()), attachments::OUTPUT_MAX);
        assert_eq!(short, "short paste");
        let quoted = format!("'{}'", shot.display());
        let (dragged, _) = composer.on_paste(&quoted, Some(dir.path()), attachments::OUTPUT_MAX);
        assert_eq!(dragged, "[Image #1] ");
        composer.images.insert(2, ("clipboard".into(), PNG.to_vec()));
        let composed = composer.compose(
            &format!("look {token}and [Image #1] [Image #2] [Image #9]"),
            Some(dir.path()),
            attachments::OUTPUT_MAX,
        );
        assert!(composed.text.starts_with("look line 0\n") && composed.text.contains("line 29"));
        assert!(composed.text.contains("[Image #1]"));
        let names: Vec<&str> = composed.images.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(names, ["shot.png", "clipboard"]);
        assert!(composed.problems.is_empty(), "{:?}", composed.problems);
        assert!(composed.labels[0].starts_with("[Image #1] shot.png"));
        assert!(composed.labels[0].contains("bytes"));
        // named image files in the message are attached too
        let named = composer.compose(
            &format!("see {}", shot.display()),
            Some(dir.path()),
            attachments::OUTPUT_MAX,
        );
        assert_eq!(named.images.len(), 1);
        assert!(
            named.labels[0].starts_with(&format!("{} · ", short_path(&shot))),
            "{:?}",
            named.labels
        );
    }

    #[test]
    fn history_keeps_pasted_text_whole_and_image_paths_and_drops_clipboard_images() {
        let dir = tempfile::tempdir().unwrap();
        let shot = dir.path().join("shot.png");
        std::fs::write(&shot, PNG).unwrap();
        let mut composer = Composer::new();
        let (token, _) = composer.on_paste(&"x".repeat(1600), Some(dir.path()), attachments::OUTPUT_MAX);
        let (image, _) = composer.on_paste(
            &format!("'{}'", shot.display()),
            Some(dir.path()),
            attachments::OUTPUT_MAX,
        );
        composer.images.insert(2, ("clipboard".into(), PNG.to_vec()));
        let history = composer.for_history(&format!("{token}look {image}and [Image #2]"));
        assert!(history.starts_with(&"x".repeat(1600)));
        assert!(history.contains("shot.png"));
        assert!(!history.contains("[Image #2]") && !history.contains("[Image #1]"));
    }

    #[test]
    fn only_eight_images_attach_per_message() {
        let mut composer = Composer::new();
        let mut text = String::new();
        for i in 1..=9 {
            composer.images.insert(i, (format!("img{i}"), PNG.to_vec()));
            text.push_str(&format!("[Image #{i}] "));
        }
        let composed = composer.compose(&text, None, attachments::OUTPUT_MAX);
        assert_eq!(composed.images.len(), 8);
        assert_eq!(composed.problems, ["Only 8 images can be attached per message."]);
    }

    #[test]
    fn expand_pastes_is_single_pass_and_for_history_preserves_literal_image_tokens_inside_pastes() {
        let mut composer = Composer::new();
        let body2 = "second\n".repeat(25);
        let token2 = format!("[Pasted text #2 +{} lines]", paste_lines(&body2));
        let body1 = format!("literal {token2} and literal [Image #1]\n{}", "x\n".repeat(25));
        let token1 = format!("[Pasted text #1 +{} lines]", paste_lines(&body1));
        composer.pastes.insert(1, body1.clone());
        composer.pastes.insert(2, body2);
        composer.images.insert(1, ("clipboard".into(), PNG.to_vec()));

        assert_eq!(composer.expand_pastes(&token1), body1);
        let hist = composer.for_history(&format!("{token1} [Image #1]"));
        assert!(hist.contains("literal [Image #1]"));
        assert!(!hist.ends_with("[Image #1]"));
    }

    #[test]
    fn literal_image_token_inside_paste_is_not_attached_and_unattached_token_kept_in_history() {
        let mut composer = Composer::new();
        composer.images.insert(1, ("clipboard".into(), PNG.to_vec()));
        let body = format!("quoted [Image #1]\n{}", "line\n".repeat(25));
        let token = format!("[Pasted text #1 +{} lines]", paste_lines(&body));
        composer.pastes.insert(1, body);

        // Literal `[Image #1]` inside the expanded paste must NOT trigger attachment of image #1.
        let composed = composer.compose(&token, None, attachments::OUTPUT_MAX);
        assert!(composed.text.contains("quoted [Image #1]"));
        assert!(composed.images.is_empty(), "must not attach image from expanded paste");

        // `for_history` preserves unattached `[Image #99]` while stripping attached clipboard `[Image #1]`.
        let hist = composer.for_history("keep [Image #99] drop [Image #1]");
        assert_eq!(hist, "keep [Image #99] drop ");
    }
}
