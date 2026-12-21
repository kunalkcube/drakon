//! Terminal appearance reports share the keyboard's input stream, including while a picker is open.
//!
//! The parser keeps reports (`CSI ? 997 ; … n` for the colour scheme, `CSI ? 2031 ; … $ y` for the capability,
//! `OSC 11 ; rgb:…` for the background, `CSI 4 ; … t` for the size in pixels) out of the key bindings, and never mistakes a pasted escape sequence for a
//! terminal report: everything between `ESC [ 200 ~` and `ESC [ 201 ~` is paste text.

use crate::style::{background_theme, Theme};

/// Asks for the size of the text area in pixels, which with its size in cells gives the shape of a cell.
pub const ASK_AREA: &str = "\x1b[14t";
const AREA: &str = "\x1b[4;";
const STARTS: [&str; 4] = ["\x1b[?997;", "\x1b[?2031;", "\x1b]11;", AREA];
const PASTE_START: &str = "\x1b[200~";
const PASTE_END: &str = "\x1b[201~";

/// What a recognised report says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
    /// `CSI ? 997 ; n` : 1 asks for dark, 2 for light.
    Scheme(String),
    /// `CSI ? 2031 ; n $ y` (DECRPM): 0 unrecognized, 1 set (already enabled), 2 reset (can be enabled),
    /// 3 permanently set, 4 permanently reset.
    Mode(String),
    /// `OSC 11 ; rgb:…` : the background colour, as a theme.
    Background(Option<Theme>),
    /// `CSI 4 ; height ; width t` : the text area in pixels.
    Area { width: u32, height: u32 },
}

impl Report {
    /// The theme a report names, if it names one.
    pub fn theme(&self) -> Option<Theme> {
        match self {
            Report::Scheme(scheme) => match scheme.as_str() {
                "1" => Some(Theme::Dark),
                "2" => Some(Theme::Light),
                _ => None,
            },
            Report::Background(theme) => *theme,
            Report::Mode(_) | Report::Area { .. } => None,
        }
    }
}

/// Whether `body` (the bytes after `ESC P`, before ST) is a valid in-flight terminal DCS reply
/// (XTVERSION `>|…`, XTGETTCAP `[01]+r…`, or DECRQSS `[01]$r…`).
fn partial_dcs(body: &str) -> bool {
    let bytes = body.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    match first {
        b'>' => {
            if bytes.len() >= 2 && bytes[1] != b'|' {
                return false;
            }
        }
        b'0' | b'1' => {
            if bytes.len() >= 2 && !matches!(bytes[1], b'+' | b'$') {
                return false;
            }
        }
        _ => return false,
    }
    // Allow a single trailing ESC (first byte of ST `ESC \`), all preceding bytes printable ASCII.
    let check = bytes.strip_suffix(&[0x1b]).unwrap_or(bytes);
    check.iter().all(|&b| (0x20..=0x7e).contains(&b))
}

/// Whether `body` has already confirmed a 2-byte terminal DCS reply prefix (`>|`, `0+`, `1+`, `0$`, `1$`).
fn confirmed_dcs(body: &str) -> bool {
    body.len() >= 2 && partial_dcs(body)
}

/// A parser for the input stream: feed it bytes as they arrive, get back what are report (and paste) events, and
/// what is left over is ordinary key input.
#[derive(Debug, Default)]
pub struct ColorParser {
    pending: String,
    pasting: bool,
}

impl ColorParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn in_bracketed_paste(&self) -> bool {
        self.pasting
    }

    /// Whether a short escape sequence (like legacy Alt-Shift-P) is waiting for a timeout flush.
    pub fn has_pending_esc(&self) -> bool {
        self.pending == "\x1b" || (self.pending.starts_with("\x1bP") && !self.has_pending_report())
    }

    /// Whether an appearance report or confirmed VT DCS reply is mid-arrival and should not be flushed early.
    pub fn has_pending_report(&self) -> bool {
        let pending = self.pending.as_str();
        pending.contains('\x1b')
            && (STARTS.iter().any(|start| start.starts_with(pending))
                || (pending.starts_with("\x1bP") && pending.len() <= 256 && confirmed_dcs(&pending[2..]))
                || (pending.len() <= 256 && partial(pending)))
    }

    /// Feed `data`: returns the reports found in order, and the plain key input (with pasted text passed through
    /// as it came, bracketed).
    pub fn feed(&mut self, data: &str) -> (Vec<Report>, String) {
        self.pending.push_str(data);
        let mut reports = Vec::new();
        let mut keys = String::new();
        loop {
            if self.pasting {
                if let Some(end) = self.pending.find(PASTE_END) {
                    let at = end + PASTE_END.len();
                    keys.push_str(&self.pending[..at]);
                    self.pending.drain(..at);
                    self.pasting = false;
                    continue;
                }
                // still inside: pass it on, but keep a tail that could be half of the end marker
                let safe = safe_tail(&self.pending, PASTE_END);
                keys.push_str(&self.pending[..safe]);
                self.pending.drain(..safe);
                break;
            }
            if self.pending.is_empty() {
                break;
            }
            if let Some((report, len)) = report_at(&self.pending) {
                reports.push(report);
                self.pending.drain(..len);
                continue;
            }
            if self.pending.starts_with(PASTE_START) {
                keys.push_str(PASTE_START);
                self.pending.drain(..PASTE_START.len());
                self.pasting = true;
                continue;
            }
            // VT DCS sequences (`ESC P ... ESC \`) are terminal replies, not composer text.
            // A lone 2-byte `ESC P` waits briefly and flushes as Alt-Shift-P on timeout;
            // non-DCS bytes following `ESC P` immediately release Alt-Shift-P without blackholing input.
            if self.pending.starts_with("\x1bP") {
                let rest = &self.pending[2..];
                if let Some(end) = rest.find("\x1b\\") {
                    if partial_dcs(&rest[..end]) {
                        self.pending.drain(..2 + end + 2);
                        continue;
                    }
                }
                if rest.is_empty() || (self.pending.len() <= 256 && partial_dcs(rest)) {
                    break;
                }
                // Not a valid DCS reply (or exceeded size cap): release `ESC P` as Alt-p so
                // Termina does not enter DCS state and swallow subsequent user keystrokes.
                keys.push_str("\x1bp");
                self.pending.drain(..2);
                continue;
            }
            if let Some(rest) = self.pending.strip_prefix("\x1b[27;") {
                if let Some((modifier, _)) = rest.split_once(";13~") {
                    if let Ok(mask) = modifier.parse::<u8>() {
                        keys.push_str(&format!("\x1b[13;{mask}u"));
                        self.pending.drain(..9 + modifier.len());
                        continue;
                    }
                }
                if rest.len() < 8 && rest.chars().all(|c| c.is_ascii_digit() || c == ';') {
                    break;
                }
            }
            if self.holds_a_report_start() {
                break; // a start or partial report we have not all of yet
            }
            let end = self.pending.as_bytes()[1..]
                .iter()
                .position(|&b| b == 0x1b)
                .map(|i| i + 1)
                .unwrap_or(self.pending.len());
            keys.push_str(&self.pending[..end]);
            self.pending.drain(..end);
        }
        (reports, keys)
    }

    /// End of input (or of the Escape-key timeout): whatever is incomplete is ordinary key input again, except a
    /// half report, which may span reads longer than the timeout and is kept.
    pub fn flush(&mut self) -> String {
        let mut keys = String::new();
        if !self.pending.is_empty() && !self.has_pending_report() {
            let pending = std::mem::take(&mut self.pending);
            if let Some(rest) = pending.strip_prefix("\x1bP") {
                keys.push_str("\x1bp");
                keys.push_str(rest);
            } else {
                keys.push_str(&pending);
            }
        }
        keys
    }

    /// Whether what is pending could still become a report: it is the start of one (or of a paste), or of the shape
    /// a report has while its payload arrives. A lone ESC is not held: it is the Escape key, given back at once.
    fn holds_a_report_start(&self) -> bool {
        let pending = self.pending.as_str();
        if pending.is_empty() || pending == "\x1b" {
            return false;
        }
        STARTS
            .iter()
            .chain([&PASTE_START, &"\x1b[27;"])
            .any(|start| start.starts_with(pending))
            || (pending.len() <= 256 && partial(pending))
    }
}

/// How much of `text` is safe to pass on while looking for `marker`: everything but a tail that is a prefix of it.
fn safe_tail(text: &str, marker: &str) -> usize {
    let max = marker.len().min(text.len());
    for keep in (1..=max).rev() {
        if text.as_bytes()[text.len() - keep..] == marker.as_bytes()[..keep] {
            return text.len() - keep;
        }
    }
    text.len()
}

fn digits_and_semicolons(s: &str) -> usize {
    s.chars().take_while(|c| c.is_ascii_digit() || *c == ';').count()
}

/// A complete report at the start of `text`: what it says, and how many bytes it takes.
fn report_at(text: &str) -> Option<(Report, usize)> {
    for start in ["\x1b[?997;", "\x1b[?2031;"] {
        if let Some(rest) = text.strip_prefix(start) {
            let n = digits_and_semicolons(rest);
            let after = rest.get(n..).unwrap_or("");
            let mode = start.contains("2031");
            let len = if mode {
                after.strip_prefix("$y")?;
                n + 2
            } else {
                after.strip_prefix('n')?;
                n + 1
            };
            let payload = rest[..n].to_string();
            return Some((
                if mode {
                    Report::Mode(payload)
                } else {
                    Report::Scheme(payload)
                },
                start.len() + len,
            ));
        }
    }
    if let Some(rest) = text.strip_prefix(AREA) {
        // Ctrl+End and the like start the same way and end in another letter.
        let (height, width) = rest[..digits_and_semicolons(rest)].split_once(';')?;
        let len = AREA.len() + height.len() + 1 + width.len() + 1;
        let (height, width) = (height.parse().ok()?, width.parse().ok()?);
        return text[..len.min(text.len())]
            .ends_with('t')
            .then_some((Report::Area { width, height }, len));
    }
    if let Some(rest) = text.strip_prefix("\x1b]11;") {
        let stop = rest.find(['\x07', '\x1b']).unwrap_or(rest.len());
        let body = &rest[..stop];
        let tail = &rest[stop..];
        // Python's report regex requires a terminator (BEL or ST) before treating the reply as complete.
        let len = if tail.starts_with('\x07') {
            1
        } else if tail.starts_with("\x1b\\") {
            2
        } else {
            return None; // no end yet (or no valid terminator): the reply is still arriving / not a report
        };
        // The body is the reply as the terminal sent it ("rgb:…"), terminator and all.
        return Some((Report::Background(background_theme(body)), 5 + stop + len));
    }
    None
}

/// Whether `text` could still become a report (so it must wait rather than be read as keys).
fn partial(text: &str) -> bool {
    if let Some(rest) = text.strip_prefix("\x1b[?997;").or_else(|| text.strip_prefix(AREA)) {
        let n = digits_and_semicolons(rest);
        return n == rest.len();
    }
    if let Some(rest) = text.strip_prefix("\x1b[?2031;") {
        let n = digits_and_semicolons(rest);
        let after = &rest[n..];
        return after.is_empty() || after == "$";
    }
    if let Some(body) = text.strip_prefix("\x1b]11;") {
        return !body.contains(['\x07', '\x1b']) || (text.ends_with('\x1b') && !text.ends_with("\x1b\\"));
    }
    false
}

/// The appearance negotiation: asks the terminal what it supports and whether it is dark or light, and reports a
/// change it is subscribed to.
#[derive(Debug, Default)]
pub struct TerminalTheme {
    auto: bool,
    mode: Option<String>,
    owns_mode: bool,
    pending: String,
}

impl TerminalTheme {
    pub fn new() -> Self {
        Self::default()
    }

    /// The mode the terminal reported (remembered as it was before we changed it).
    pub fn mode(&self) -> Option<&str> {
        self.mode.as_deref()
    }

    pub fn auto(&self) -> bool {
        self.auto
    }

    /// Follow the terminal's appearance: ask what it supports the first time, then subscribe.
    pub fn set_auto(&mut self, on: bool) -> String {
        if self.auto == on {
            return String::new();
        }
        self.auto = on;
        if on {
            if self.mode.is_none() {
                return "\x1b[?2031$p".to_string();
            }
            return self.subscribe();
        }
        if self.owns_mode {
            self.owns_mode = false;
            return "\x1b[?2031l".to_string();
        }
        String::new()
    }

    /// Ask the terminal to tell us when its appearance changes (only when it said it can).
    pub fn subscribe(&mut self) -> String {
        if !self.auto || !matches!(self.mode.as_deref(), Some("1" | "2" | "3")) {
            return String::new();
        }
        let mut out = String::new();
        if self.mode.as_deref() == Some("2") && !self.owns_mode {
            out.push_str("\x1b[?2031h");
            self.owns_mode = true;
        }
        out.push_str("\x1b[?996n");
        out
    }

    /// Ask for a fresh background reading (`/theme auto` run again).
    pub fn refresh(&self) -> String {
        "\x1b]11;?\x1b\\".to_string()
    }

    /// Take a report in: returns the theme it changed to, when one did. Any bytes that must be written back
    /// (subscribing once the capability mode arrives) are queued for [`TerminalTheme::take_output`].
    pub fn report(&mut self, report: &Report) -> Option<Theme> {
        if let Report::Mode(mode) = report {
            if self.mode.is_none() {
                self.mode = Some(mode.clone());
                let out = self.subscribe();
                self.pending.push_str(&out);
            }
            return None;
        }
        let name = report.theme();
        if let Some(theme) = name {
            if self.auto {
                return Some(theme);
            }
        }
        None
    }

    /// Bytes waiting to be written to the terminal after reports were taken in.
    pub fn take_output(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }

    /// Leaving: put the terminal back as it was.
    pub fn close(&mut self) -> String {
        self.set_auto(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(parser: &mut ColorParser, data: &str) -> (Vec<Report>, String) {
        parser.feed(data)
    }

    #[test]
    fn the_area_in_pixels_is_read_and_keys_that_start_like_it_stay_keys() {
        let mut parser = ColorParser::new();
        let area = [Report::Area {
            width: 1040,
            height: 594,
        }];
        assert_eq!(
            feed(&mut parser, "a\x1b[4;594;1040tb"),
            (area.to_vec(), "ab".to_string())
        );
        let (reports, keys) = feed(&mut parser, "\x1b[4;594;10");
        assert!(reports.is_empty() && keys.is_empty(), "still arriving");
        assert_eq!(feed(&mut parser, "40t"), (area.to_vec(), String::new()));
        for key in ["\x1b[4~", "\x1b[4;5~"] {
            assert_eq!(feed(&mut parser, key), (vec![], key.to_string()), "End, Ctrl+End");
        }
    }

    #[test]
    fn a_scheme_report_is_read_and_taken_out_of_the_keys() {
        let mut parser = ColorParser::new();
        let (reports, keys) = feed(&mut parser, "\x1b[?997;1n");
        assert_eq!(reports, [Report::Scheme("1".into())]);
        assert_eq!(keys, "");
        assert_eq!(reports[0].theme(), Some(Theme::Dark));
        let (reports, _) = feed(&mut parser, "\x1b[?997;2n");
        assert_eq!(reports[0].theme(), Some(Theme::Light));
        let (reports, _) = feed(&mut parser, "\x1b[?997;4n");
        assert_eq!(reports[0].theme(), None);
    }

    #[test]
    fn reports_are_found_between_ordinary_keys() {
        let mut parser = ColorParser::new();
        let (reports, keys) = feed(&mut parser, "ab\x1b[?997;2ncd");
        assert_eq!(reports.len(), 1);
        assert_eq!(keys, "abcd");
    }

    #[test]
    fn a_report_split_across_reads_waits_for_the_rest() {
        let mut parser = ColorParser::new();
        let (reports, keys) = feed(&mut parser, "\x1b[?99");
        assert!(reports.is_empty());
        assert_eq!(keys, "");
        let (reports, keys) = feed(&mut parser, "7;2n");
        assert_eq!(reports, [Report::Scheme("2".into())]);
        assert_eq!(keys, "");
        // and one split in the middle of the OSC payload
        let (reports, keys) = feed(&mut parser, "\x1b]11;rgb:ffff/ff");
        assert!(reports.is_empty());
        assert_eq!(keys, "");
        let (reports, _) = feed(&mut parser, "ff/ffff\x07");
        assert_eq!(reports, [Report::Background(Some(Theme::Light))]);
    }

    #[test]
    fn the_capability_mode_is_queried_and_subscribed_to() {
        let mut parser = ColorParser::new();
        let (reports, _) = feed(&mut parser, "\x1b[?2031;2$y");
        assert_eq!(reports, [Report::Mode("2".into())]);
        assert_eq!(reports[0].theme(), None);
        let mut theme = TerminalTheme::new();
        assert_eq!(theme.set_auto(true), "\x1b[?2031$p");
        // the mode arrives: it subscribes now, turning the mode on first since it is "reset / on request"
        assert_eq!(theme.report(&reports[0]), None);
        assert_eq!(theme.mode(), Some("2"));
        // a mode that is permanently set or already set is queried without re-enabling
        let mut always = TerminalTheme::new();
        always.set_auto(true);
        always.report(&Report::Mode("3".into()));
        assert_eq!(always.subscribe(), "\x1b[?996n");
        let mut already_set = TerminalTheme::new();
        already_set.set_auto(true);
        already_set.report(&Report::Mode("1".into()));
        // mode 1 means "set" (already enabled): query current scheme without setting ownership
        assert_eq!(already_set.subscribe(), "\x1b[?996n");
    }

    #[test]
    fn the_owned_mode_is_given_back_on_close() {
        let mut theme = TerminalTheme::new();
        theme.set_auto(true);
        theme.report(&Report::Mode("2".into()));
        assert_eq!(theme.close(), "\x1b[?2031l");
        assert_eq!(theme.close(), "", "only once");
        let mut other = TerminalTheme::new();
        other.set_auto(true);
        other.report(&Report::Mode("3".into()));
        assert_eq!(other.close(), "", "a mode we did not turn on is left alone");
    }

    #[test]
    fn appearance_reports_only_count_while_following_the_terminal() {
        let mut theme = TerminalTheme::new();
        assert_eq!(theme.report(&Report::Scheme("2".into())), None, "auto is off");
        theme.set_auto(true);
        assert_eq!(theme.report(&Report::Scheme("2".into())), Some(Theme::Light));
        assert_eq!(theme.report(&Report::Background(Some(Theme::Dark))), Some(Theme::Dark));
        assert_eq!(theme.report(&Report::Mode("2".into())), None);
        assert_eq!(theme.report(&Report::Background(None)), None);
        assert_eq!(theme.refresh(), "\x1b]11;?\x1b\\");
        assert!(theme.auto());
    }

    #[test]
    fn a_capability_reply_queues_its_subscription_output() {
        let mut theme = TerminalTheme::new();
        theme.set_auto(true);
        assert_eq!(theme.report(&Report::Mode("2".into())), None);
        assert_eq!(theme.take_output(), "\x1b[?2031h\x1b[?996n");
        assert_eq!(theme.take_output(), "", "drained once");
    }

    #[test]
    fn an_osc11_reply_without_a_terminator_waits_for_the_rest() {
        let mut parser = ColorParser::new();
        let (reports, keys) = feed(&mut parser, "\x1b]11;rgb:ffff/ffff/ffff");
        assert!(reports.is_empty(), "no terminator yet: {reports:?}");
        assert_eq!(keys, "");
        let (reports, keys) = feed(&mut parser, "\x07");
        assert_eq!(reports, [Report::Background(Some(Theme::Light))]);
        assert_eq!(keys, "");
    }

    #[test]
    fn a_pasted_escape_sequence_is_paste_not_a_report() {
        let mut parser = ColorParser::new();
        let (reports, keys) = feed(&mut parser, "\x1b[200~echo \x1b[?997;2n hi\x1b[201~");
        assert!(reports.is_empty(), "a report inside a paste is text: {reports:?}");
        assert_eq!(keys, "\x1b[200~echo \x1b[?997;2n hi\x1b[201~");
        assert!(!parser.in_bracketed_paste());
        // a report after the paste ends is read again
        let (reports, keys) = feed(&mut parser, "\x1b[?997;1n");
        assert_eq!(reports, [Report::Scheme("1".into())]);
        assert_eq!(keys, "");
    }

    #[test]
    fn a_paste_split_across_reads_stays_a_paste() {
        let mut parser = ColorParser::new();
        let (reports, keys) = feed(&mut parser, "\x1b[200~a\x1b[?99");
        assert!(reports.is_empty());
        assert_eq!(
            keys, "\x1b[200~a\x1b[?99",
            "inside a paste nothing is held back for a report"
        );
        assert!(parser.in_bracketed_paste());
        let (reports, keys) = feed(&mut parser, "7;2n b\x1b[201~");
        assert!(reports.is_empty());
        assert_eq!(keys, "7;2n b\x1b[201~");
        assert!(!parser.in_bracketed_paste());
    }

    #[test]
    fn the_paste_begin_marker_itself_can_arrive_in_pieces() {
        let mut parser = ColorParser::new();
        let (_, keys) = feed(&mut parser, "\x1b[20");
        assert_eq!(keys, "");
        let (_, keys) = feed(&mut parser, "0~x");
        assert_eq!(keys, "\x1b[200~x");
        assert!(parser.in_bracketed_paste());
    }

    #[test]
    fn an_incomplete_report_is_kept_past_the_escape_timeout() {
        let mut parser = ColorParser::new();
        let (_, keys) = feed(&mut parser, "\x1b[?997;");
        assert_eq!(keys, "");
        assert_eq!(parser.flush(), "", "a half report may still arrive");
        let (reports, _) = feed(&mut parser, "2n");
        assert_eq!(reports, [Report::Scheme("2".into())]);

        let mut parser = ColorParser::new();
        let _ = feed(&mut parser, "\x1b]11;rgb:ffff");
        assert_eq!(parser.flush(), "");
        let (reports, _) = feed(&mut parser, "/ffff/ffff\x1b\\");
        assert_eq!(reports, [Report::Background(Some(Theme::Light))]);
    }

    #[test]
    fn a_lone_escape_still_works() {
        let mut parser = ColorParser::new();
        let (_, keys) = feed(&mut parser, "a\x1b");
        assert_eq!(keys, "a\x1b", "nothing follows it yet, so it is passed on as it is");
        // the ESC alone waits for what comes after it, then flush gives it back
        assert_eq!(parser.flush(), "");
        // but a report's start is not given up
        let mut parser = ColorParser::new();
        let _ = feed(&mut parser, "\x1b[?");
        assert_eq!(parser.flush(), "");
    }

    #[test]
    fn ordinary_escape_sequences_are_keys() {
        let mut parser = ColorParser::new();
        let (reports, keys) = feed(&mut parser, "\x1b[A\x1b[13;2u");
        assert!(reports.is_empty());
        assert_eq!(keys, "\x1b[A\x1b[13;2u");
        let mut parser = ColorParser::new();
        let (_, keys) = feed(&mut parser, "hello");
        assert_eq!(keys, "hello");
        // the cursor's show/hide is not an appearance report: it comes through as keys
        let (_, keys) = feed(&mut parser, "\x1b[?25l\x1b[?25h");
        assert_eq!(keys, "\x1b[?25l\x1b[?25h");
    }

    #[test]
    fn color_parser_passes_unicode_through_without_splitting_a_codepoint() {
        let mut parser = ColorParser::new();
        let (reports, keys) = parser.feed("é漢🙂");
        assert!(reports.is_empty());
        assert_eq!(keys, "é漢🙂");
        assert_eq!(parser.flush(), "");
    }

    #[test]
    fn the_background_reply_round_trips_through_the_parser() {
        let mut parser = ColorParser::new();
        let (reports, _) = feed(&mut parser, "\x1b]11;rgb:0000/0000/0000\x07");
        assert_eq!(reports, [Report::Background(Some(Theme::Dark))]);
        let (reports, _) = feed(&mut parser, "\x1b]11;rgb:ffff/ffff/ffff\x1b\\");
        assert_eq!(reports, [Report::Background(Some(Theme::Light))]);
        let (reports, _) = feed(&mut parser, "\x1b]11;rgb:zzzz/0000/0000\x07");
        assert_eq!(reports, [Report::Background(None)]);
    }

    #[test]
    fn dcs_sequences_are_discarded_without_leaking_while_lone_alt_shift_p_flushes() {
        let mut parser = ColorParser::new();
        let (reports, keys) = feed(&mut parser, "a\x1bP1+r544e=787465726d\x1b\\b");
        assert!(reports.is_empty());
        assert_eq!(keys, "ab");

        // Split DCS across reads is buffered until ST and never leaked.
        let (_, keys) = feed(&mut parser, "\x1bP>|kitty");
        assert_eq!(keys, "");
        assert_eq!(parser.flush(), "");
        let (_, keys) = feed(&mut parser, "(0.35)\x1b\\ok");
        assert_eq!(keys, "ok");

        // Lone legacy Alt-Shift-P (ESC P) resolves on timeout flush.
        let (_, keys) = feed(&mut parser, "\x1bP");
        assert_eq!(keys, "");
        assert_eq!(parser.flush(), "\x1bp");
    }

    #[test]
    fn alt_shift_p_followed_by_keystrokes_is_not_blackholed() {
        // Alt-Shift-P followed immediately by ordinary typing in one read.
        let mut parser = ColorParser::new();
        let (reports, keys) = feed(&mut parser, "\x1bPhello");
        assert!(reports.is_empty());
        assert_eq!(keys, "\x1bphello");
        assert!(!parser.has_pending_report());

        // Split across two reads: ESC P then 'x'.
        let (_, keys) = feed(&mut parser, "\x1bP");
        assert_eq!(keys, "");
        let (_, keys) = feed(&mut parser, "x");
        assert_eq!(keys, "\x1bpx");

        // ESC P followed by ambiguous '1' then non-DCS 'a' releases both cleanly.
        let (_, keys) = feed(&mut parser, "\x1bP1");
        assert_eq!(keys, "");
        let (_, keys) = feed(&mut parser, "a");
        assert_eq!(keys, "\x1bp1a");

        // ESC P followed by ambiguous '1' that times out drains on flush instead of hanging.
        let (_, keys) = feed(&mut parser, "\x1bP1");
        assert_eq!(keys, "");
        assert!(!parser.has_pending_report());
        assert_eq!(parser.flush(), "\x1bp1");
    }
}
