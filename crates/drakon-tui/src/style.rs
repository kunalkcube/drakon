//! Colours for the terminal, shared by the scrollback and the input area.
//!
//! Two palettes: dark (the default) and light. `"theme": "light"` in the config (or `/theme`) picks one; without a
//! setting the terminal is asked for its background colour (OSC 11), and `COLORFGBG` is the fallback.
//!
//! Ink, jade and ember, after the logo: the mark and the text are ink, in greys with a breath of jade; what a person
//! acts on, the context bar and the working dot, is jade; the shell's `$` and `!`, the one tool, are ember. Green,
//! red and yellow mean ok, error and warning and nothing else, which is why the accent is none of them: the context
//! bar is always on screen and must not look like an alarm.
//!
//! The background is the terminal's own, so a colour is chosen against the common ones (see the tests), and red and
//! green also differ in lightness, for eyes that do not tell them apart by hue.

use std::sync::OnceLock;

use ratatui::style::{Color, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// An sRGB colour, the unit every palette role and every meter cell holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    /// `#RRGGBB` in a const context, so a palette reads exactly like the Python one.
    pub const fn hex(s: &str) -> Self {
        let bytes = s.as_bytes();
        if bytes.len() != 7 || bytes[0] != b'#' {
            panic!("a colour is #RRGGBB");
        }
        let mut out = [0u8; 3];
        let mut i = 0;
        while i < 3 {
            out[i] = nibble(bytes[1 + i * 2]) * 16 + nibble(bytes[2 + i * 2]);
            i += 1;
        }
        Self(out[0], out[1], out[2])
    }

    pub const fn to_color(self) -> Color {
        Color::Rgb(self.0, self.1, self.2)
    }

    pub const fn channels(self) -> [u8; 3] {
        [self.0, self.1, self.2]
    }
}

const fn nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => panic!("a colour is hexadecimal"),
    }
}

/// Dark or light: which palette the terminal's background wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Theme {
    Dark,
    Light,
}

impl Theme {
    pub const fn as_str(self) -> &'static str {
        match self {
            Theme::Dark => "dark",
            Theme::Light => "light",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim() {
            "dark" => Some(Theme::Dark),
            "light" => Some(Theme::Light),
            _ => None,
        }
    }

    pub fn palette(self) -> Palette {
        match self {
            Theme::Dark => Palette::dark(),
            Theme::Light => Palette::light(),
        }
    }
}

/// Every colour the interface draws with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub accent: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub rule: Rgb,
    pub ok: Rgb,
    pub err: Rgb,
    pub warn: Rgb,
    pub code: Rgb,
    pub shell: Rgb,
    /// The Python palette's `str`: string literals in code.
    pub string: Rgb,
    pub num: Rgb,
    pub add_bg: Rgb,
    pub del_bg: Rgb,
    pub add: Rgb,
    pub del: Rgb,
    pub band: Rgb,
}

impl Palette {
    pub fn dark() -> Self {
        DARK
    }

    pub fn light() -> Self {
        LIGHT
    }

    /// Ink on paper: whether this palette is for a dark background (the `text` role's lightness decides).
    pub fn is_dark(&self) -> bool {
        crate::meter::oklch(self.text).0 > 0.6
    }

    pub fn fg(&self, colour: Rgb) -> Style {
        Style::default().fg(colour.to_color())
    }
}

pub const DARK: Palette = Palette {
    accent: Rgb::hex("#54D6C9"),
    text: Rgb::hex("#E4E9E9"),
    dim: Rgb::hex("#99A4A4"),
    rule: Rgb::hex("#606C6B"),
    ok: Rgb::hex("#7EDF7A"),
    err: Rgb::hex("#F9667A"),
    warn: Rgb::hex("#F3CD52"),
    code: Rgb::hex("#90BFF3"),
    shell: Rgb::hex("#FE9950"),
    string: Rgb::hex("#D5D5A0"),
    num: Rgb::hex("#D5A1E5"),
    add_bg: Rgb::hex("#1C3F27"),
    del_bg: Rgb::hex("#4C131A"),
    add: Rgb::hex("#97ECA3"),
    del: Rgb::hex("#FDB4BA"),
    band: Rgb::hex("#243130"),
};

/// The same hues on paper, deepened until each reads as well as it does on dark.
pub const LIGHT: Palette = Palette {
    accent: Rgb::hex("#03736B"),
    text: Rgb::hex("#131A19"),
    dim: Rgb::hex("#555D5C"),
    rule: Rgb::hex("#96A1A0"),
    ok: Rgb::hex("#1F791F"),
    err: Rgb::hex("#A80234"),
    warn: Rgb::hex("#826204"),
    code: Rgb::hex("#1D5DA7"),
    shell: Rgb::hex("#B04A03"),
    string: Rgb::hex("#576315"),
    num: Rgb::hex("#7F2997"),
    add_bg: Rgb::hex("#D9FADF"),
    del_bg: Rgb::hex("#FED3D6"),
    add: Rgb::hex("#136022"),
    del: Rgb::hex("#9A0B2C"),
    band: Rgb::hex("#E1ECEB"),
};

/// The theme decision with the terminal's answer and `COLORFGBG` handed in.
pub fn detect_from(setting: Option<&str>, background: Option<Theme>, fgbg: Option<&str>) -> Theme {
    if let Some(theme) = setting.and_then(Theme::parse) {
        return theme;
    }
    background.unwrap_or_else(|| fgbg_theme(fgbg))
}

/// `COLORFGBG` is "foreground;background" (sometimes with more fields); a light background is 7 or 15.
pub fn fgbg_theme(fgbg: Option<&str>) -> Theme {
    let background = fgbg
        .and_then(|value| value.split(';').next_back())
        .and_then(|field| field.trim().parse::<i32>().ok());
    match background {
        Some(7 | 15) => Theme::Light,
        _ => Theme::Dark,
    }
}

/// Decode an OSC 11 RGB reply, whether read at startup or through the interactive input parser.
pub fn background_theme(reply: &str) -> Option<Theme> {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        regex::Regex::new(
            r"(?x)^(?:\x1b\]11;)?rgb:([0-9a-fA-F]{1,4})/([0-9a-fA-F]{1,4})/([0-9a-fA-F]{1,4})(?:\x07|\x1b\\)?$",
        )
        .expect("valid OSC 11 regex")
    });
    let caps = pattern.captures(reply)?;
    let channel = |i: usize| -> f32 {
        let text = caps.get(i).map(|m| m.as_str()).unwrap_or("0");
        let value = u32::from_str_radix(text, 16).unwrap_or(0) as f32;
        value / (16f32.powi(text.len() as i32) - 1.0)
    };
    let (r, g, b) = (channel(1), channel(2), channel(3));
    Some(if 0.2126 * r + 0.7152 * g + 0.0722 * b > 0.5 {
        Theme::Light
    } else {
        Theme::Dark
    })
}

// ---- CJK-aware word wrapping ------------------------------------------------------------------------------------- #
// The terminal wraps at spaces, so a run of Chinese or Japanese text, which has none, is one "word": a sentence that
// does not fit the rest of a line moves to the next one whole and leaves the line half empty. Here every CJK
// character is a word of its own, with closing punctuation kept on its character and opening punctuation on the next
// one, so a line never starts with "，" or ends with "（".

fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{2e80}'..='\u{2fff}' | '\u{3040}'..='\u{30ff}' | '\u{3100}'..='\u{31ff}' | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}' | '\u{ac00}'..='\u{d7af}' | '\u{f900}'..='\u{faff}')
}

fn is_open_punct(c: char) -> bool {
    "（「『【《〈〔［｛“‘".contains(c)
}

fn is_close_punct(c: char) -> bool {
    "，。、；：！？）」』】》〉〕］｝”’…—·％".contains(c)
}

fn char_at(text: &str, index: usize) -> Option<char> {
    text.get(index..)?.chars().next()
}

/// One "word" starting at `pos`, as the wrapping regex sees it: leading spaces, the token, trailing spaces.
fn word_end(text: &str, pos: usize) -> Option<usize> {
    let rest = &text[pos..];
    // The regex is `\\s*(?:A|B|C)\\s*`, tried in that order: the spaces it opens with are not given back when a
    // branch fails, so a branch starts where the last one did.
    let mut lead = 0;
    while let Some(c) = char_at(rest, lead) {
        if !c.is_whitespace() {
            break;
        }
        lead += c.len_utf8();
    }
    let mut matched = None;
    // [OPEN]* [CJK] [CLOSE]*
    let mut j = lead;
    while let Some(c) = char_at(rest, j) {
        if !is_open_punct(c) {
            break;
        }
        j += c.len_utf8();
    }
    if let Some(c) = char_at(rest, j) {
        if is_cjk(c) {
            j += c.len_utf8();
            while let Some(c) = char_at(rest, j) {
                if !is_close_punct(c) {
                    break;
                }
                j += c.len_utf8();
            }
            matched = Some(j);
        }
    }
    // [OPEN CLOSE]+
    if matched.is_none() {
        let mut k = lead;
        while let Some(c) = char_at(rest, k) {
            if !(is_open_punct(c) || is_close_punct(c)) {
                break;
            }
            k += c.len_utf8();
        }
        if k > lead {
            matched = Some(k);
        }
    }
    // [^ \\s CJK OPEN CLOSE]+ [CLOSE]*
    if matched.is_none() {
        let mut k = lead;
        while let Some(c) = char_at(rest, k) {
            if c.is_whitespace() || is_cjk(c) || is_open_punct(c) || is_close_punct(c) {
                break;
            }
            k += c.len_utf8();
        }
        if k > lead {
            while let Some(c) = char_at(rest, k) {
                if !is_close_punct(c) {
                    break;
                }
                k += c.len_utf8();
            }
            matched = Some(k);
        }
    }
    let mut end = matched?;
    while let Some(c) = char_at(rest, end) {
        if !c.is_whitespace() {
            break;
        }
        end += c.len_utf8();
    }
    Some(pos + end)
}

/// The spans of `text` the wrapper treats as words, byte ranges: the Rust reading of `style.py`'s `_words`.
pub fn word_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < text.len() {
        match word_end(text, pos) {
            Some(end) if end > pos => {
                out.push((pos, end));
                pos = end;
            }
            _ => break,
        }
    }
    out
}

/// Display cells `text` takes on the terminal, measured by extended grapheme clusters.
pub fn width(text: &str) -> usize {
    text.graphemes(true).map(UnicodeWidthStr::width).sum()
}

/// Cut `text` to `max` cells, ending with "…" when cut (never splitting a grapheme cluster).
pub fn fit(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if width(text) <= max {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    let budget = max.saturating_sub(1);
    for g in text.graphemes(true) {
        let w = UnicodeWidthStr::width(g);
        if used + w > budget {
            break;
        }
        out.push_str(g);
        used += w;
    }
    out.push('…');
    out
}

/// Pad `text` with spaces to `cells` display cells (never cut).
pub fn pad(text: &str, cells: usize) -> String {
    format!("{text}{}", " ".repeat(cells.saturating_sub(width(text))))
}

/// The grapheme clusters of `text` that sit in terminal cells `start..end` (end not included).
pub fn cells(text: &str, start: usize, end: usize) -> String {
    if start >= end {
        return String::new();
    }
    let mut out = String::new();
    let mut col = 0;
    for g in text.graphemes(true) {
        let w = UnicodeWidthStr::width(g);
        if w == 0 {
            if !out.is_empty() && col < end {
                out.push_str(g);
            }
            continue;
        }
        if start <= col && col + w <= end {
            out.push_str(g);
        }
        col += w;
        if col >= end {
            break;
        }
    }
    out
}

/// Split `text` into (head that fits in `max` cells, rest), always taking at least one grapheme cluster.
fn split_cells(text: &str, max: usize) -> (&str, &str) {
    let mut used = 0;
    let mut at = 0;
    for g in text.graphemes(true) {
        let w = UnicodeWidthStr::width(g);
        if used + w > max && at > 0 {
            break;
        }
        used += w;
        at += g.len();
    }
    text.split_at(at)
}

/// `text` wrapped to `width` cells, a line per `\n` of it: the CJK-aware replacement for the terminal's own wrap.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            out.push(String::new());
            continue;
        }
        wrap_paragraph(paragraph, width, &mut out);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn wrap_paragraph(text: &str, max_width: usize, out: &mut Vec<String>) {
    let start_len = out.len();
    let mut line = String::new();
    let mut line_width = 0;
    for (start, end) in word_ranges(text) {
        let mut word = &text[start..end];
        if line.is_empty() {
            word = word.trim_start();
        }
        if word.is_empty() {
            continue;
        }
        // a word that does not fit starts a new line (its trailing spaces are kept, as a terminal keeps them)
        if line_width > 0 && line_width + width(word) > max_width {
            out.push(std::mem::take(&mut line));
            line_width = 0;
            word = word.trim_start();
            if word.is_empty() {
                continue;
            }
        }
        let mut rest = word;
        while line_width + width(rest) > max_width {
            let room = max_width - line_width;
            if room == 0 {
                out.push(std::mem::take(&mut line));
                line_width = 0;
                continue;
            }
            let (head, tail) = split_cells(rest, room);
            line.push_str(head);
            out.push(std::mem::take(&mut line));
            line_width = 0;
            rest = tail;
        }
        if !rest.is_empty() {
            line.push_str(rest);
            line_width += width(rest);
        }
    }
    if !line.is_empty() || out.len() == start_len {
        out.push(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The WCAG contrast ratio of two colours, 1 to 21.
    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let luminance = |c: Rgb| {
            let [r, g, b] = c.channels().map(|v| {
                let v = v as f64 / 255.0;
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            });
            0.2126 * r + 0.7152 * g + 0.0722 * b
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn every_text_colour_is_legible_on_the_common_terminal_backgrounds() {
        // black, VS Code, One Dark, Ubuntu, Catppuccin Mocha, Solarized Dark
        let dark = ["#000000", "#1F1F1F", "#282C34", "#300A24", "#1E1E2E", "#002B36"];
        // white, VS Code, Catppuccin Latte, Solarized Light
        let light = ["#FFFFFF", "#F8F8F8", "#EFF1F5", "#FDF6E3"];
        for (p, backgrounds) in [(Palette::dark(), &dark[..]), (Palette::light(), &light[..])] {
            let text = [
                ("accent", p.accent),
                ("text", p.text),
                ("dim", p.dim),
                ("ok", p.ok),
                ("err", p.err),
                ("warn", p.warn),
                ("code", p.code),
                ("shell", p.shell),
                ("string", p.string),
                ("num", p.num),
            ];
            for (name, colour) in text {
                for bg in backgrounds.iter().map(|hex| Rgb::hex(hex)).chain([p.band]) {
                    let ratio = contrast(colour, bg);
                    assert!(ratio >= 4.5, "{name} on {bg:?}: {ratio:.2}");
                }
            }
            for (name, fg, bg) in [
                ("added", p.add, p.add_bg),
                ("removed", p.del, p.del_bg),
                ("text on added", p.text, p.add_bg),
                ("text on removed", p.text, p.del_bg),
                ("a search match", p.band, p.accent),
            ] {
                assert!(contrast(fg, bg) >= 4.5, "{name}: {:.2}", contrast(fg, bg));
            }
        }
    }

    #[test]
    fn dark_and_light_are_the_palette_they_look_like() {
        assert!(Palette::dark().is_dark());
        assert!(!Palette::light().is_dark());
        assert_eq!(Theme::Light.as_str(), "light");
        assert_eq!(Theme::Dark.as_str(), "dark");
        assert_eq!(Theme::parse(" dark "), Some(Theme::Dark));
        assert_eq!(Theme::parse("grey"), None);
        assert_eq!(Theme::Light.palette(), Palette::light());
    }

    #[test]
    fn theme_detection_prefers_the_setting_then_the_terminal_then_colorfgbg() {
        assert_eq!(
            detect_from(Some("light"), Some(Theme::Dark), Some("0;15")),
            Theme::Light
        );
        assert_eq!(detect_from(Some("dark"), Some(Theme::Light), None), Theme::Dark);
        assert_eq!(detect_from(Some("auto"), Some(Theme::Light), Some("0;0")), Theme::Light);
        assert_eq!(detect_from(None, None, Some("0;15")), Theme::Light);
        assert_eq!(detect_from(None, None, Some("15;0")), Theme::Dark);
        assert_eq!(detect_from(None, None, Some("0;7")), Theme::Light);
        assert_eq!(detect_from(None, None, Some("0;default")), Theme::Dark);
        assert_eq!(detect_from(None, None, None), Theme::Dark);
        assert_eq!(detect_from(None, None, Some("")), Theme::Dark);
        assert_eq!(fgbg_theme(Some("0;0;15")), Theme::Light);
    }

    #[test]
    fn osc11_replies_are_read_by_luminance() {
        assert_eq!(background_theme("rgb:0000/0000/0000"), Some(Theme::Dark));
        assert_eq!(background_theme("rgb:ffff/ffff/ffff"), Some(Theme::Light));
        assert_eq!(background_theme("\x1b]11;rgb:1e1e/1e1e/1e1e\x07"), Some(Theme::Dark));
        assert_eq!(background_theme("\x1b]11;rgb:ffff/ffff/ffff\x1b\\"), Some(Theme::Light));
        assert_eq!(background_theme("rgb:f/f/f"), Some(Theme::Light));
        assert_eq!(background_theme("rgb:0/0/0"), Some(Theme::Dark));
        assert_eq!(background_theme("not a reply"), None);
        assert_eq!(background_theme(""), None);
        // pure green is brighter than pure blue at equal lightness, as the eye sees it
        assert_eq!(background_theme("rgb:0000/ffff/0000"), Some(Theme::Light));
        assert_eq!(background_theme("rgb:0000/0000/ffff"), Some(Theme::Dark));
    }

    #[test]
    fn words_split_cjk_per_character_and_keep_punctuation_with_it() {
        let words = |text: &str| -> Vec<String> {
            word_ranges(text)
                .iter()
                .map(|(a, b)| text[*a..*b].to_string())
                .collect()
        };
        assert_eq!(words("你好世界"), ["你", "好", "世", "界"]);
        // an opening bracket stays with the character after it, a closing one with the character before
        assert_eq!(words("他说：「你好。」"), ["他", "说：", "「你", "好。」"]);
        assert_eq!(words("（你好）"), ["（你", "好）"]);
        // latin words keep their spaces, and are not split at a CJK boundary
        assert_eq!(words("hello 世界 ok"), ["hello ", "世", "界 ", "ok"]);
        assert!(words("").is_empty());
        assert!(words("   ").is_empty());
    }

    #[test]
    fn a_cjk_sentence_wraps_at_every_character() {
        assert_eq!(wrap_text("你好世界你好世界", 4), ["你好", "世界", "你好", "世界"]);
        assert_eq!(wrap_text("一二三四五", 6), ["一二三", "四五"]);
        // a closing mark stays with the character before it, so a line never starts with one
        let lines = wrap_text("你好，世界", 4);
        assert_eq!(lines, ["你", "好，", "世界"]);
        assert!(wrap_text("你好，世界", 6).iter().all(|line| !line.starts_with('，')));
    }

    #[test]
    fn latin_text_wraps_greedily_at_spaces() {
        assert_eq!(wrap_text("the quick brown fox", 10), ["the quick ", "brown fox"]);
        assert_eq!(wrap_text("the quick brown fox", 80), ["the quick brown fox"]);
        assert_eq!(wrap_text("", 10), [""]);
        assert_eq!(wrap_text("one\ntwo", 10), ["one", "two"]);
        assert_eq!(wrap_text("one\n\ntwo", 10), ["one", "", "two"]);
    }

    #[test]
    fn a_word_longer_than_the_line_is_folded() {
        assert_eq!(wrap_text("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap_text("ab abcdefghij", 4), ["ab ", "abcd", "efgh", "ij"]);
        // wide characters are folded by cells, not by count
        assert_eq!(wrap_text("你好世界", 4), ["你好", "世界"]);
        assert!(wrap_text("abcdef", 1).iter().all(|line| width(line) <= 1));
    }

    #[test]
    fn widths_fit_pad_and_cells_count_cjk_as_two() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("你好"), 4);
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("abc", 4), "abc");
        assert_eq!(fit("你好世界", 4), "你…");
        assert_eq!(pad("你好", 5), "你好 ");
        assert_eq!(pad("abc", 2), "abc");
        assert_eq!(cells("你好世界", 2, 4), "好");
        assert_eq!(cells("abcdef", 1, 4), "bcd");
        assert_eq!(fit("abcdef", 0), "");
        assert_eq!(cells("你好世界", 1, 3), "");
        assert_eq!(wrap_text("one\n   \ntwo", 10), ["one", "", "two"]);
    }

    #[test]
    fn grapheme_width_and_slicing_preserve_zwj_vs16_and_combining_marks() {
        assert_eq!(width("👩‍💻"), 2);
        assert_eq!(width("❤️"), 2);
        assert_eq!(width("e\u{301}x"), 2);
        assert_eq!(fit("👩‍💻❤️!", 4), "👩‍💻…");
        assert_eq!(cells("👩‍💻x", 0, 2), "👩‍💻");
        assert_eq!(cells("👩‍💻x", 0, 1), "");
        assert_eq!(cells("👩‍💻x", 2, 3), "x");
        // Combining accent stays with its base and is never duplicated into adjacent or empty slices.
        assert_eq!(cells("e\u{301}x", 0, 1), "e\u{301}");
        assert_eq!(cells("e\u{301}x", 1, 2), "x");
        assert_eq!(cells("e\u{301}x", 1, 1), "");
        assert_eq!(wrap_text("👩‍💻❤️", 2), ["👩‍💻", "❤️"]);
    }

    #[test]
    fn colours_round_trip_through_hex_and_ratatui() {
        let c = Rgb::hex("#0a1B2c");
        assert_eq!(c, Rgb(10, 27, 44));
        assert_eq!(c.to_color(), Color::Rgb(10, 27, 44));
        assert_eq!(c.channels(), [10, 27, 44]);
    }
}
