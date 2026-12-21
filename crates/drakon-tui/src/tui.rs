//! The live bottom of the interactive screen and the arrow-key pickers.
//!
//! Everything the agent prints scrolls above. Below it, while the model works, the thread's live end: an activity
//! line (what it is doing, for how long, what is queued); then the input between two rules; then either suggestions
//! for `/` commands and `@` files, the shortcut list (`?`), or the workspace and usage footer.

use std::cell::Cell;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::footer::Footer;
use crate::meter::{self, MeterKind, Slam};
use crate::stats::FooterStyle;
use crate::style::{self, fit, pad, width, Palette};

/// The shortcuts, as `?` lists them.
pub const SHORTCUTS: &[(&str, &str)] = &[
    ("/", "commands"),
    ("@", "mention a file"),
    ("!", "shell command"),
    ("enter", "send"),
    ("alt+enter", "new line"),
    ("↑ ↓", "history"),
    ("ctrl+r", "search history"),
    ("ctrl+g", "edit in $EDITOR"),
    ("alt+p", "switch model"),
    ("esc", "stop the model"),
    ("esc esc", "rewind, or clear"),
    ("ctrl+o", "expand details"),
    ("ctrl+v", "paste an image"),
    ("pgup pgdn", "scroll"),
    ("ctrl+f", "search"),
    ("alt+↑ ↓", "your messages"),
    ("ctrl+l", "redraw"),
    ("ctrl+d", "quit"),
];

/// Rows of the `/` and `@` menu shown at once.
pub const MENU_ROWS: usize = 8;

/// A zero-width mark placed at the end of a soft-wrapped line so copy selection joins it with a space.
const WRAP_SPACE: char = '\u{2063}';

/// `text` with the copy marks taken out: what the terminal shows.
pub fn visible(text: &str) -> String {
    text.chars().filter(|c| *c != WRAP_SPACE).collect()
}

/// One position in the log: (line, cell).
pub type Pos = (usize, usize);

/// Everything the session prints, for the full screen: the pane above the input shows the newest lines, or earlier
/// ones while scrolled back.
#[derive(Debug)]
pub struct ScreenLog {
    styled: Vec<Line<'static>>,
    lines: Vec<String>,
    width: usize,
    offset: usize,
    page: usize,
    top: usize,
    height: usize,
    query: String,
    query_lower: String,
    found: Option<Pos>,
    marks: Vec<usize>,
    sel: Option<(Pos, Pos)>,
    word: bool,
    pressed: Option<(Instant, Pos)>,
}

impl Default for ScreenLog {
    fn default() -> Self {
        Self {
            styled: Vec::new(),
            lines: vec![String::new()],
            width: 80,
            offset: 0,
            page: 10,
            top: 0,
            height: 0,
            query: String::new(),
            query_lower: String::new(),
            found: None,
            marks: Vec::new(),
            sel: None,
            word: false,
            pressed: None,
        }
    }
}

impl ScreenLog {
    pub fn new() -> Self {
        Self::default()
    }

    // The renderer already wrapped these lines. Keep the plain representation
    // in sync for selection, scrollback and message jumps, without rewrapping.
    pub(crate) fn set_rendered(&mut self, width: usize, start: usize, lines: Vec<Line<'static>>, marks: Vec<usize>) {
        let anchor = (self.offset > 0).then_some(self.count().saturating_sub(self.offset));
        self.width = width;
        self.lines.truncate(start);
        self.styled.truncate(start);
        self.lines.extend(lines.iter().map(ToString::to_string));
        self.styled.extend(lines);
        self.marks.retain(|&i| i < start);
        self.marks.extend(marks);
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        if let Some(end) = anchor {
            self.offset = self.count().saturating_sub(end);
        }
    }

    /// Record the current display width (the renderer owns line wrapping).
    pub fn reflow(&mut self, width: usize) {
        self.width = width;
    }

    /// What there is to show: a last line still empty is where the next print goes, not a line.
    pub fn count(&self) -> usize {
        if self.lines.last().map(|l| l.is_empty()).unwrap_or(false) {
            self.lines.len() - 1
        } else {
            self.lines.len()
        }
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn offset(&self) -> usize {
        self.offset
    }

    /// The log line at the pane's first row, as last drawn.
    pub fn top(&self) -> usize {
        self.top
    }

    pub fn viewport_height(&self) -> usize {
        self.height
    }

    fn update_viewport(&mut self, height: usize) -> std::ops::Range<usize> {
        let count = self.count();
        self.page = height.saturating_sub(2).max(1);
        self.height = height;
        self.offset = self.offset.min(count.saturating_sub(height));
        let end = count - self.offset;
        self.top = end.saturating_sub(height);
        self.top..end
    }

    /// The lines the pane shows at `height` rows, newest at the bottom unless scrolled back.
    pub fn view(&mut self, height: usize) -> Vec<String> {
        let range = self.update_viewport(height);
        let mut shown: Vec<String> = self.lines[range].to_vec();
        if self.offset > 0 {
            if let Some(last) = shown.last_mut() {
                *last = format!("  ↓ {} newer lines · scroll down, PgDn or End", self.offset);
            }
        }
        shown
    }

    /// The pane's text, an offset counted in lines: positive scrolls back.
    pub fn scroll(&mut self, lines: isize) {
        let count = self.count();
        let most = count.saturating_sub(self.height.max(1));
        self.offset = (self.offset as isize + lines).clamp(0, most as isize) as usize;
    }

    pub fn scroll_back(&mut self, lines: usize) {
        self.scroll(lines as isize);
    }

    pub fn scroll_forward(&mut self, lines: usize) {
        self.scroll(-(lines as isize));
    }

    pub fn page(&self) -> usize {
        self.page
    }

    /// Draw the current viewport, including scroll position and drag selection.
    pub fn draw(&mut self, frame: &mut Frame, area: Rect, palette: &Palette) {
        let width = area.width as usize;
        let range = self.update_viewport(area.height as usize);
        let visible_len = range.len();
        let log_lines: Vec<Line> = range
            .clone()
            .enumerate()
            .map(|(i, row)| {
                if self.offset > 0 && i + 1 == visible_len {
                    return Line::styled(
                        format!("  ↓ {} newer lines · scroll down, PgDn or End", self.offset),
                        Style::default().fg(palette.dim.to_color()),
                    );
                }
                self.styled
                    .get(row)
                    .cloned()
                    .unwrap_or_else(|| Line::raw(visible(&self.lines[row])))
            })
            .collect();
        frame.render_widget(Paragraph::new(log_lines), area);
        if !self.query_lower.is_empty() {
            for (i, row) in range.clone().enumerate() {
                if self.offset > 0 && i + 1 == visible_len {
                    break;
                }
                for (start, end) in self.matches(row) {
                    let n = end.min(width).saturating_sub(start);
                    if n == 0 {
                        continue;
                    }
                    let style = if self.found == Some((row, start)) {
                        Style::default()
                            .fg(palette.band.to_color())
                            .bg(palette.accent.to_color())
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                            .fg(palette.warn.to_color())
                            .bg(palette.band.to_color())
                            .add_modifier(Modifier::UNDERLINED)
                    };
                    frame
                        .buffer_mut()
                        .set_style(Rect::new(area.x + start as u16, area.y + i as u16, n as u16, 1), style);
                }
            }
        }
        if let Some(((first, left), (last, right))) = self.selection() {
            for (i, row) in range.enumerate() {
                if row < first || row > last {
                    continue;
                }
                let x = if row == first { left } else { 0 };
                let end = if row == last {
                    right
                } else {
                    style::width(&self.lines[row])
                };
                let n = end.min(width).saturating_sub(x);
                if n > 0 {
                    frame.buffer_mut().set_style(
                        Rect::new(
                            area.x.saturating_add(x as u16),
                            area.y.saturating_add(i as u16),
                            n as u16,
                            1,
                        ),
                        Style::default().add_modifier(Modifier::REVERSED),
                    );
                }
            }
        }
    }

    /// Scroll so that log line `line` is on the pane's row `row` (as far as the log goes).
    pub fn show_line(&mut self, line: usize, row: usize) {
        let height = if self.height == 0 { 20 } else { self.height };
        self.offset = self
            .count()
            .saturating_sub(line.saturating_sub(row) + height)
            .min(self.count().saturating_sub(height));
        self.top = (self.count() - self.offset).saturating_sub(height);
    }

    pub fn bottom(&mut self) {
        self.offset = 0;
        self.top = self.count().saturating_sub(self.height.max(1));
    }

    pub fn marks(&self) -> &[usize] {
        &self.marks
    }

    /// Scroll to the start of your message before (`step` -1) or after (+1) the one at the top of the pane; past
    /// the last one, to the newest output. False when there is none that way.
    pub fn to_mark(&mut self, step: isize) -> bool {
        let mut marks = self.marks.clone();
        marks.sort_unstable();
        let top = self.top;
        let ahead: Vec<usize> = if step < 0 {
            marks.into_iter().filter(|m| *m < top).collect()
        } else {
            marks.into_iter().filter(|m| *m > top).collect()
        };
        let Some(target) = (if step < 0 { ahead.last() } else { ahead.first() }) else {
            if step > 0 && self.offset > 0 {
                self.bottom();
                return true;
            }
            return false;
        };
        self.show_line(*target, 0);
        true
    }

    // ---- Ctrl-F -------------------------------------------------------------------------------------------- #
    /// Mark `query` everywhere and scroll to a match: the one moved to last while it still matches (as more is
    /// typed), else the nearest above it (`step` -1, as `less` searches up a log read from its end) or below it
    /// (+1). From the newest output at first; at either end it goes round. Returns (which match, how many).
    pub fn search(&mut self, query: &str, step: isize) -> (usize, usize) {
        self.query = query.to_string();
        self.query_lower = query.to_lowercase();
        let q = &self.query_lower;
        let mut hits: Vec<Pos> = Vec::new();
        if !q.is_empty() {
            for (n, line) in self.lines.iter().enumerate().take(self.count()) {
                let text = line.to_lowercase();
                let mut at = text.find(q);
                while let Some(found) = at {
                    hits.push((n, width(&text[..found])));
                    at = text[found + q.len()..].find(q).map(|i| found + q.len() + i);
                }
            }
        }
        if hits.is_empty() {
            self.found = None;
            return (0, 0);
        }
        let here = self.found.unwrap_or((self.count(), 0));
        let pick = if step == 0 && hits.contains(&here) {
            hits.iter().position(|h| *h == here).unwrap_or(0)
        } else if step <= 0 {
            hits.iter().rposition(|h| *h < here).unwrap_or(hits.len() - 1)
        } else {
            hits.iter().position(|h| *h > here).unwrap_or(0)
        };
        self.found = Some(hits[pick]);
        let height = if self.height == 0 { 20 } else { self.height };
        let row = height.saturating_sub(1) / 2;
        self.show_line(hits[pick].0, row);
        (pick + 1, hits.len())
    }

    pub fn end_search(&mut self) {
        self.query.clear();
        self.query_lower.clear();
        self.found = None;
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn found(&self) -> Option<Pos> {
        self.found
    }

    /// Where `query` appears in a shown line, as cell ranges: every match.
    pub fn matches(&self, line: usize) -> Vec<(usize, usize)> {
        if self.query_lower.is_empty() {
            return Vec::new();
        }
        let Some(raw) = self.lines.get(line) else {
            return Vec::new();
        };
        let text = raw.to_lowercase();
        let q = &self.query_lower;
        let q_width = width(q);
        let mut out = Vec::new();
        let mut at = text.find(q);
        while let Some(found) = at {
            let start = width(&text[..found]);
            out.push((start, start + q_width));
            at = text[found + q.len()..].find(q).map(|i| found + q.len() + i);
        }
        out
    }

    // ---- selection ----------------------------------------------------------------------------------------- #
    /// A press at (row, cell) of the pane: starts a selection, or takes the word under it on a double click.
    pub fn press(&mut self, row: usize, col: usize, now: Instant) {
        let at = (self.top + row, col);
        let last = self.pressed;
        self.pressed = Some((now, at));
        self.sel = Some((at, at));
        self.word = false;
        if let Some((when, previous)) = last {
            if now.duration_since(when) < Duration::from_millis(400) && previous == at {
                let text = self.lines.get(at.0).cloned().unwrap_or_default();
                if let Some((start, end)) = word_at(&text, col).into_iter().next() {
                    self.sel = Some(((at.0, start), (at.0, end.saturating_sub(1))));
                    self.word = true;
                }
            }
        }
    }

    pub fn drag(&mut self, row: usize, col: usize) {
        if self.sel.is_none() {
            return;
        }
        if row == 0 && self.top > 0 {
            self.offset += 1;
        } else if row + 1 >= self.height && self.offset > 0 {
            self.offset -= 1;
        }
        let row = self.top + row.min(self.height.saturating_sub(1));
        self.sel = Some((self.sel.unwrap().0, (row, col)));
    }

    /// The selection's text, once taken.
    pub fn release(&mut self) -> Option<String> {
        let text = self.selected();
        if text.is_empty() {
            self.sel = None;
            return None;
        }
        Some(text)
    }

    /// The selection from its first cell up to the cell after its last (a press and release on one cell, a click,
    /// selects nothing).
    pub fn selection(&self) -> Option<(Pos, Pos)> {
        let (first, last) = self.sel?;
        if first == last && !self.word {
            return None;
        }
        let (a, b) = if first <= last { (first, last) } else { (last, first) };
        Some((a, (b.0, b.1 + 1)))
    }

    /// The selected text, as it was written: wrapped lines joined, the marks taken out.
    pub fn selected(&self) -> String {
        let Some((first, last)) = self.selection() else {
            return String::new();
        };
        let mut out: Vec<String> = Vec::new();
        let mut join = false;
        for (n, line) in self
            .lines
            .iter()
            .enumerate()
            .take(last.0.saturating_add(1))
            .skip(first.0)
        {
            let shown = visible(line);
            let start = if n == first.0 { first.1 } else { 0 };
            let end = if n == last.0 { last.1 } else { usize::MAX };
            let text = style::cells(&shown, start, end);
            let text = text.trim_end();
            let wrapped = line.trim_end().ends_with(WRAP_SPACE);
            if join {
                if let Some(previous) = out.last_mut() {
                    previous.push(' ');
                    previous.push_str(text.trim_start());
                } else {
                    out.push(text.trim_start().to_string());
                }
            } else {
                out.push(text.to_string());
            }
            join = wrapped;
        }
        dedent(&out.join("\n"))
    }
}

/// The word under cell `col` of `text`, as cell ranges.
fn word_at(text: &str, col: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = None;
    let mut at = 0;
    for g in text.graphemes(true) {
        let w = UnicodeWidthStr::width(g);
        let is_word = g
            .chars()
            .next()
            .is_some_and(|ch| ch.is_alphanumeric() || "_-./~:@%+=".contains(ch));
        if is_word && start.is_none() {
            start = Some(at);
        }
        if !is_word {
            if let Some(cell) = start.take() {
                out.push((cell, at));
            }
        }
        at += w;
    }
    if let Some(cell) = start {
        out.push((cell, at));
    }
    out.into_iter().filter(|(a, b)| *a <= col && col < *b).collect()
}

fn placeholder_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\[Pasted text #\d+ \+\d+ lines\]|\[Image #\d+\]").expect("valid pattern"))
}

/// Text as Python's `textwrap.dedent` takes it: the common leading whitespace gone.
pub fn dedent(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut common: Option<&str> = None;
    for line in &lines {
        let blank = line.trim().is_empty();
        if blank {
            continue;
        }
        let indent: &str = &line[..line.len() - line.trim_start().len()];
        common = Some(match common {
            None => indent,
            Some(seen) => {
                let n: usize = seen
                    .chars()
                    .zip(indent.chars())
                    .take_while(|(a, b)| a == b)
                    .map(|(a, _)| a.len_utf8())
                    .sum();
                &seen[..n]
            }
        });
    }
    let common = common.unwrap_or("");
    lines
        .iter()
        .map(|line| line.strip_prefix(common).unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A history of what was sent, newest last, kept across messages.
#[derive(Debug, Default, Clone)]
pub struct History {
    strings: Vec<String>,
    at: Option<usize>,
}

impl History {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, text: &str) {
        const MAX_HISTORY: usize = 1_000;
        if text.trim().is_empty() {
            return;
        }
        if self.strings.last().map(|s| s.as_str()) != Some(text) {
            self.strings.push(text.to_string());
            if self.strings.len() > MAX_HISTORY {
                let excess = self.strings.len() - MAX_HISTORY;
                self.strings.drain(..excess);
            }
        }
        self.at = None;
    }

    pub fn strings(&self) -> &[String] {
        &self.strings
    }

    /// The one before the current position (↑), if there is one.
    pub fn previous(&mut self) -> Option<String> {
        if self.strings.is_empty() {
            return None;
        }
        let at = match self.at {
            Some(0) => 0,
            Some(i) => i - 1,
            None => self.strings.len() - 1,
        };
        self.at = Some(at);
        Some(self.strings[at].clone())
    }

    /// The one after it (↓); past the newest, None (back to what was typed).
    // the history's own step, not an iterator's: it moves a position that outlives the call
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<String> {
        let at = self.at?;
        if at + 1 >= self.strings.len() {
            self.at = None;
            return None;
        }
        self.at = Some(at + 1);
        Some(self.strings[at + 1].clone())
    }

    pub fn reset(&mut self) {
        self.at = None;
    }

    /// What was sent that matches `query`, newest first (Ctrl-R).
    pub fn search(&self, query: &str) -> Vec<String> {
        let q = query.to_lowercase();
        let mut out: Vec<String> = self
            .strings
            .iter()
            .filter(|s| s.to_lowercase().contains(&q))
            .cloned()
            .collect();
        out.reverse();
        out
    }
}

/// The text editor's state: the buffer, the cursor (a char index), a kill ring and the last search.
#[derive(Debug, Default, Clone)]
pub struct InputArea {
    text: Vec<char>,
    cursor: usize,
    /// The anchor of a selection, when one is being made (Shift + arrows).
    anchor: Option<usize>,
    kill_ring: VecDeque<String>,
    yank_start: Option<usize>,
    last_search: String,
    undo: Vec<(Vec<char>, usize)>,
    wrap_width: Cell<usize>,
}

/// What an input key did: the editor changed, or the caller has something to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputOutcome {
    /// Nothing to do.
    Handled,
    /// Not a key the editor knows: the caller decides.
    Ignored,
    /// Enter: send the text.
    Submit(String),
    /// Alt-Enter, Shift-Enter, Ctrl-J: a new line (already inserted).
    NewLine,
    /// ↑ on an empty input while the model works: take back the last queued message.
    TakeBack,
    /// ↑ / ↓: the history, one step back or forward.
    HistoryPrev,
    HistoryNext,
    /// Ctrl-R: search what was sent.
    HistorySearch,
    /// Alt-P: the model picker.
    ModelPicker,
    /// Esc Esc on an empty input: rewind.
    Rewind,
    /// Ctrl-D on an empty input: quit.
    Quit,
    /// Esc: stop the turn; on a half-written message, the first press only says what another does.
    Escape,
    /// A message the input carries out itself: a flash to show.
    Flash(String),
}

impl InputArea {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn from_text(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        let cursor = chars.len();
        Self {
            text: chars,
            cursor,
            ..Self::default()
        }
    }

    pub fn text(&self) -> String {
        self.text.iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn set_text(&mut self, text: &str) {
        self.text = text.chars().collect();
        self.cursor = self.text.len();
        self.anchor = None;
        self.yank_start = None;
        self.undo.clear();
    }

    #[cfg(test)]
    pub fn kill_ring(&self) -> Vec<String> {
        self.kill_ring.iter().cloned().collect()
    }

    /// The query Ctrl-R searches with: the last one used, or what is typed on the line so far.
    pub fn search_query(&self) -> String {
        self.last_search.clone()
    }

    pub fn set_search_query(&mut self, query: &str) {
        self.last_search = query.to_string();
    }

    /// Insert text at the cursor (a menu accept or a pasted image token), keeping the cursor after it.
    pub fn insert_text(&mut self, text: &str) {
        self.insert_str(text);
    }

    /// Delete `count` characters before the cursor (accepting a completion replaces its token).
    pub fn delete_before_chars(&mut self, count: usize) {
        let end = self.cursor;
        let start = end.saturating_sub(count);
        if start < end {
            self.text.drain(start..end);
            self.cursor = start;
            self.anchor = None;
            self.yank_start = None;
        }
    }

    /// The cursor's line and column, for drawing.
    #[cfg(test)]
    pub fn row_col(&self) -> (usize, usize) {
        let before: String = self.text[..self.cursor.min(self.text.len())].iter().collect();
        let row = before.matches('\n').count();
        let last_line = before.rsplit('\n').next().unwrap_or("");
        (row, width(last_line))
    }

    #[cfg(test)]
    pub fn lines(&self) -> Vec<String> {
        let text = self.text();
        text.split('\n').map(|s| s.to_string()).collect()
    }

    /// Everything before the cursor (for the backslash-newline shortcut).
    pub fn text_before_cursor(&self) -> String {
        self.text[..self.cursor.min(self.text.len())].iter().collect()
    }

    /// Everything after the cursor (for the space a completed command adds).
    pub fn text_after_cursor(&self) -> String {
        self.text[self.cursor.min(self.text.len())..].iter().collect()
    }

    fn placeholder_span_near(&self, idx: usize) -> Option<(usize, usize)> {
        const MAX_PLACEHOLDER_CHARS: usize = 80;
        if idx >= self.text.len() {
            return None;
        }
        let min_open = idx.saturating_sub(MAX_PLACEHOLDER_CHARS);
        let mut open = None;
        let mut i = idx;
        loop {
            let c = self.text[i];
            if c == '[' {
                open = Some(i);
                break;
            }
            if !c.is_ascii() || c == '\n' || (i < idx && c == ']') || i == min_open {
                break;
            }
            i -= 1;
        }
        let start = open?;
        let max_close = (start + MAX_PLACEHOLDER_CHARS).min(self.text.len());
        let mut close = None;
        for (j, &c) in self.text.iter().enumerate().take(max_close).skip(idx) {
            if c == ']' {
                close = Some(j);
                break;
            }
            if !c.is_ascii() || c == '\n' || (j > start && c == '[') {
                break;
            }
        }
        let end = close? + 1;
        is_placeholder_slice(&self.text[start..end]).then_some((start, end))
    }

    /// The placeholder span `[Image #n]` / `[Pasted text #n +N lines]` that Backspace or Delete would cut whole.
    fn placeholder_at(&self, before: bool) -> Option<(usize, usize)> {
        if before {
            let idx = self.cursor.checked_sub(1)?;
            self.placeholder_span_near(idx)
        } else {
            self.placeholder_span_near(self.cursor)
        }
    }

    /// The selected range, if any.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let anchor = self.anchor?;
        if anchor == self.cursor {
            return None;
        }
        Some((anchor.min(self.cursor), anchor.max(self.cursor)))
    }

    fn insert(&mut self, ch: char) {
        self.delete_selection();
        // Typing inside a placeholder moves past the whole token, never splitting it.
        if let Some((_, end)) = self.placeholder_around(self.cursor) {
            self.cursor = end;
        }
        self.text.insert(self.cursor, ch);
        self.cursor += 1;
        self.yank_start = None;
    }

    fn insert_str(&mut self, text: &str) {
        self.delete_selection();
        if let Some((_, end)) = self.placeholder_around(self.cursor) {
            self.cursor = end;
        }
        let before_len = self.text.len();
        self.text.splice(self.cursor..self.cursor, text.chars());
        self.cursor += self.text.len() - before_len;
        self.yank_start = None;
    }

    fn placeholder_around(&self, pos: usize) -> Option<(usize, usize)> {
        self.placeholder_span_near(pos)
            .filter(|&(start, end)| start < pos && pos < end)
    }

    fn delete_selection(&mut self) -> bool {
        let Some((start, end)) = self.selection() else {
            return false;
        };
        self.text.drain(start..end);
        self.cursor = start;
        self.anchor = None;
        true
    }

    /// Backspace: the selection, the placeholder token before the cursor whole, or the character before the cursor.
    pub fn backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
        if let Some((start, end)) = self.placeholder_at(true) {
            self.text.drain(start..end);
            self.cursor = start;
            self.yank_start = None;
            return;
        }
        if self.cursor > 0 {
            let start = self.previous_boundary(self.cursor);
            self.text.drain(start..self.cursor);
            self.cursor = start;
        }
        self.yank_start = None;
    }

    /// Delete: the selection, the placeholder token at the cursor whole, or the character after the cursor.
    pub fn delete(&mut self) {
        if self.delete_selection() {
            return;
        }
        if let Some((start, end)) = self.placeholder_at(false) {
            self.text.drain(start..end);
            self.cursor = start;
            self.yank_start = None;
            return;
        }
        if self.cursor < self.text.len() {
            let end = self.next_boundary(self.cursor);
            self.text.drain(self.cursor..end);
        }
        self.yank_start = None;
    }

    fn previous_boundary(&self, at: usize) -> usize {
        if at == 0 {
            return 0;
        }
        let at = at.min(self.text.len());
        if self.text[at - 1].is_ascii()
            && !(at >= 2 && self.text[at - 2] == '\r' && self.text[at - 1] == '\n')
            && self.text.get(at).is_none_or(|c| c.is_ascii())
        {
            return at - 1;
        }
        let mut win_start = at - 1;
        while win_start > 0 && !self.text[win_start].is_ascii() {
            win_start -= 1;
        }
        if win_start > 0 && self.text[win_start] == '\n' && self.text[win_start - 1] == '\r' {
            win_start -= 1;
        }
        let mut win_end = at;
        while win_end < self.text.len() && !self.text[win_end].is_ascii() {
            win_end += 1;
        }
        let slice: String = self.text[win_start..win_end].iter().collect();
        let mut pos = win_start;
        let mut prev = win_start;
        for g in slice.graphemes(true) {
            let next = pos + g.chars().count();
            if pos < at {
                prev = pos;
            }
            if next >= at {
                break;
            }
            pos = next;
        }
        prev
    }

    fn next_boundary(&self, at: usize) -> usize {
        if at >= self.text.len() {
            return self.text.len();
        }
        if self.text[at].is_ascii()
            && !(self.text[at] == '\r' && self.text.get(at + 1) == Some(&'\n'))
            && self.text.get(at + 1).is_none_or(|c| c.is_ascii())
        {
            return at + 1;
        }
        let mut win_start = at;
        while win_start > 0 && !self.text[win_start].is_ascii() {
            win_start -= 1;
        }
        let mut win_end = at + 1;
        while win_end < self.text.len() && !self.text[win_end].is_ascii() {
            win_end += 1;
        }
        if win_end < self.text.len() && self.text[win_end - 1] == '\r' && self.text[win_end] == '\n' {
            win_end += 1;
        }
        let slice: String = self.text[win_start..win_end].iter().collect();
        let mut pos = win_start;
        for g in slice.graphemes(true) {
            pos += g.chars().count();
            if pos > at {
                return pos;
            }
        }
        self.text.len()
    }

    pub fn left(&mut self) {
        self.cursor = self.previous_boundary(self.cursor);
        self.anchor = None;
        self.yank_start = None;
    }

    pub fn right(&mut self) {
        self.cursor = self.next_boundary(self.cursor);
        self.anchor = None;
        self.yank_start = None;
    }

    /// Ctrl-←: to the start of the word before.
    pub fn word_left(&mut self) {
        while self.cursor > 0 && self.text[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
        }
        while self.cursor > 0 && !self.text[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
        }
        self.anchor = None;
        self.yank_start = None;
    }

    /// Ctrl-→: past the end of the word after.
    pub fn word_right(&mut self) {
        while self.cursor < self.text.len() && self.text[self.cursor].is_whitespace() {
            self.cursor += 1;
        }
        while self.cursor < self.text.len() && !self.text[self.cursor].is_whitespace() {
            self.cursor += 1;
        }
        self.anchor = None;
        self.yank_start = None;
    }

    pub fn home(&mut self) {
        while self.cursor > 0 && self.text[self.cursor - 1] != '\n' {
            self.cursor -= 1;
        }
        self.anchor = None;
        self.yank_start = None;
    }

    pub fn end(&mut self) {
        while self.cursor < self.text.len() && self.text[self.cursor] != '\n' {
            self.cursor += 1;
        }
        self.anchor = None;
        self.yank_start = None;
    }

    /// Move between display rows, preserving the visible cell column.
    fn visual_rows(&self) -> Vec<Vec<(usize, usize)>> {
        let room = self.wrap_width.get();
        let room = if room == 0 { usize::MAX } else { room };
        let text = self.text();
        let mut rows = vec![vec![(0, 0)]];
        let mut pos = 0;
        let mut col: usize = 0;
        let bangs = shell_bangs(&text);
        for g in text.graphemes(true) {
            if g == "\n" {
                pos += g.chars().count();
                col = 0;
                rows.push(vec![(pos, 0)]);
                continue;
            }
            // Account for the displayed separator after ! / !! relative to the usual two-cell prompt.
            let w = if pos < bangs {
                usize::from(pos == 1)
            } else {
                UnicodeWidthStr::width(g)
            };
            if col > 0 && col.saturating_add(w) > room {
                col = 0;
                rows.push(vec![(pos, 0)]);
            }
            pos += g.chars().count();
            col += w;
            rows.last_mut().unwrap().push((pos, col));
        }
        rows
    }
    fn move_visual(&mut self, step: isize) -> bool {
        let rows = self.visual_rows();
        // A wrap boundary appears at both ends; the renderer places it on the next row.
        let Some(row) = rows.iter().rposition(|r| r.iter().any(|&(p, _)| p == self.cursor)) else {
            return false;
        };
        let target = row as isize + step;
        if target < 0 || target >= rows.len() as isize {
            return false;
        }
        let col = rows[row]
            .iter()
            .find(|&&(p, _)| p == self.cursor)
            .map(|&(_, c)| c)
            .unwrap_or(0);
        let target_row = &rows[target as usize];
        let mut next = target_row
            .iter()
            .take_while(|&&(_, c)| c <= col)
            .last()
            .unwrap_or(&target_row[0])
            .0;
        // At a soft wrap the same offset is drawn on the following row.
        if step < 0 && target_row.len() > 1 && next == self.cursor {
            next = target_row[target_row.len() - 2].0;
        }
        self.cursor = next;
        self.anchor = None;
        self.yank_start = None;
        true
    }
    pub fn up(&mut self) -> bool {
        self.move_visual(-1)
    }
    pub fn down(&mut self) -> bool {
        self.move_visual(1)
    }

    /// Shift-← / → / ↑ / ↓ start (and extend) a selection.
    pub fn select_left(&mut self) {
        self.start_selection();
        self.cursor = self.previous_boundary(self.cursor);
    }

    pub fn select_right(&mut self) {
        self.start_selection();
        self.cursor = self.next_boundary(self.cursor);
    }

    fn start_selection(&mut self) {
        if self.anchor.is_none() {
            self.anchor = Some(self.cursor);
        }
    }

    fn cut(&mut self, start: usize, end: usize) -> String {
        let text: String = self.text[start..end].iter().collect();
        if text.is_empty() {
            return text;
        }
        self.text.drain(start..end);
        self.cursor = start;
        if !text.trim().is_empty() {
            self.kill_ring.push_front(text.clone());
            while self.kill_ring.len() > 20 {
                self.kill_ring.pop_back();
            }
            self.yank_start = None;
        }
        text
    }

    /// Ctrl-K: to the end of the line, or the newline at its end when the cursor is on it (or the selection).
    pub fn kill_line(&mut self) {
        if self.delete_selection() {
            return;
        }
        let mut end = self.cursor;
        while end < self.text.len() && self.text[end] != '\n' {
            end += 1;
        }
        let end = if end == self.cursor && end < self.text.len() {
            end + 1
        } else {
            end
        };
        self.cut(self.cursor, end);
    }

    /// Ctrl-U: from the start of the line to the cursor (or the selection).
    pub fn kill_to_start(&mut self) {
        if self.delete_selection() {
            return;
        }
        let mut start = self.cursor;
        while start > 0 && self.text[start - 1] != '\n' {
            start -= 1;
        }
        self.cut(start, self.cursor);
    }

    /// Ctrl-W: the word before the cursor with the spaces before it, as readline kills it (or the selection).
    pub fn kill_word(&mut self) {
        if self.delete_selection() {
            return;
        }
        let mut start = self.cursor;
        while start > 0 && self.text[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !self.text[start - 1].is_whitespace() {
            start -= 1;
        }
        self.cut(start, self.cursor);
    }

    /// Alt-D: the word after the cursor.
    pub fn kill_word_forward(&mut self) {
        if self.delete_selection() {
            return;
        }
        let mut end = self.cursor;
        while end < self.text.len() && self.text[end].is_whitespace() {
            end += 1;
        }
        while end < self.text.len() && !self.text[end].is_whitespace() {
            end += 1;
        }
        self.cut(self.cursor, end);
    }

    /// Ctrl-Y: put the last kill back at the cursor.
    pub fn yank(&mut self) {
        if let Some(text) = self.kill_ring.front().cloned() {
            let inserted = text.chars().count();
            self.insert_str(&text);
            self.yank_start = Some(self.cursor.saturating_sub(inserted));
        }
    }

    /// Alt-Y: after a yank, the kill before it in its place.
    pub fn yank_pop(&mut self) {
        let Some(start) = self.yank_start else {
            return;
        };
        if start > self.text.len() || self.kill_ring.len() < 2 {
            self.yank_start = None;
            return;
        }
        let end = start + self.current_yank_len(start);
        let current = self.kill_ring.pop_front().unwrap_or_default();
        self.kill_ring.push_back(current);
        let previous = self.kill_ring.front().cloned().unwrap_or_default();
        self.text.splice(start..end, previous.chars());
        self.cursor = start + self.kill_ring[0].chars().count();
    }

    fn current_yank_len(&self, start: usize) -> usize {
        self.kill_ring
            .front()
            .map(|t| t.chars().count())
            .unwrap_or(0)
            .min(self.text.len().saturating_sub(start))
    }

    /// Ctrl-A / Ctrl-E / Ctrl-K / Ctrl-U / Ctrl-W and the rest, one key at a time.
    pub fn key(&mut self, key: Key, busy: bool, has_queued: bool) -> InputOutcome {
        if key == Key::CtrlZ {
            if let Some((text, cursor)) = self.undo.pop() {
                self.text = text;
                self.cursor = cursor;
                self.anchor = None;
                self.yank_start = None;
            }
            return InputOutcome::Handled;
        }
        let mutating = matches!(
            key,
            Key::NewLine
                | Key::Char(_)
                | Key::BackTab
                | Key::Tab
                | Key::Paste(_)
                | Key::Backspace
                | Key::Delete
                | Key::KillLine
                | Key::KillToStart
                | Key::KillWord
                | Key::KillWordForward
                | Key::Yank
                | Key::YankPop
                | Key::CtrlK
                | Key::CtrlU
                | Key::CtrlW
                | Key::CtrlY
        ) && !matches!(key, Key::Char('\n'))
            || (key == Key::CtrlD && !self.is_empty());
        let before = mutating.then(|| (self.text.clone(), self.cursor));
        let outcome = match key {
            Key::Char('\n') | Key::Enter => InputOutcome::Submit(self.text()),
            Key::NewLine => {
                self.insert('\n');
                InputOutcome::NewLine
            }
            Key::Char(c) => {
                self.insert(c);
                InputOutcome::Handled
            }
            Key::BackTab => {
                let mut start = self.cursor;
                while start > 0 && self.text[start - 1] != '\n' {
                    start -= 1;
                }
                let count = self.text[start..].iter().take(4).take_while(|&&c| c == ' ').count();
                self.text.drain(start..start + count);
                self.cursor = self.cursor.saturating_sub(count).max(start);
                self.anchor = None;
                self.yank_start = None;
                InputOutcome::Handled
            }
            Key::Tab => {
                self.insert_str("    ");
                InputOutcome::Handled
            }
            Key::Paste(text) => {
                self.insert_str(&text);
                InputOutcome::Handled
            }
            Key::Backspace => {
                self.backspace();
                InputOutcome::Handled
            }
            Key::Delete => {
                self.delete();
                InputOutcome::Handled
            }
            Key::Left => {
                self.left();
                InputOutcome::Handled
            }
            Key::Right => {
                self.right();
                InputOutcome::Handled
            }
            Key::ShiftLeft => {
                self.select_left();
                InputOutcome::Handled
            }
            Key::ShiftRight => {
                self.select_right();
                InputOutcome::Handled
            }
            Key::WordLeft => {
                self.word_left();
                InputOutcome::Handled
            }
            Key::WordRight => {
                self.word_right();
                InputOutcome::Handled
            }
            Key::Home | Key::CtrlA => {
                self.home();
                InputOutcome::Handled
            }
            Key::End | Key::CtrlE => {
                self.end();
                InputOutcome::Handled
            }
            Key::Up => {
                if busy && has_queued && self.is_empty() {
                    InputOutcome::TakeBack
                } else if !self.up() {
                    InputOutcome::HistoryPrev
                } else {
                    InputOutcome::Handled
                }
            }
            Key::Down => {
                if !self.down() {
                    InputOutcome::HistoryNext
                } else {
                    InputOutcome::Handled
                }
            }
            Key::KillLine => {
                self.kill_line();
                InputOutcome::Handled
            }
            Key::KillToStart => {
                self.kill_to_start();
                InputOutcome::Handled
            }
            Key::KillWord => {
                self.kill_word();
                InputOutcome::Handled
            }
            Key::KillWordForward => {
                self.kill_word_forward();
                InputOutcome::Handled
            }
            Key::Yank => {
                self.yank();
                InputOutcome::Handled
            }
            Key::YankPop => {
                self.yank_pop();
                InputOutcome::Handled
            }
            Key::CtrlP => InputOutcome::HistoryPrev,
            Key::CtrlN => InputOutcome::HistoryNext,
            Key::CtrlF => {
                self.right();
                InputOutcome::Handled
            }
            Key::CtrlR => InputOutcome::HistorySearch,
            Key::AltP => InputOutcome::ModelPicker,
            Key::Escape => InputOutcome::Escape,
            Key::CtrlD => {
                if self.is_empty() {
                    InputOutcome::Quit
                } else {
                    self.delete();
                    InputOutcome::Handled
                }
            }
            Key::CtrlC => InputOutcome::Escape,
            Key::CtrlK => {
                self.kill_line();
                InputOutcome::Handled
            }
            Key::CtrlU => {
                self.kill_to_start();
                InputOutcome::Handled
            }
            Key::CtrlW => {
                self.kill_word();
                InputOutcome::Handled
            }
            Key::CtrlY => {
                self.yank();
                InputOutcome::Handled
            }
            Key::CtrlL
            | Key::Help
            | Key::PageUp
            | Key::PageDown
            | Key::CtrlO
            | Key::CtrlG
            | Key::CtrlV
            | Key::CtrlX => InputOutcome::Ignored,
            Key::AltUp | Key::AltDown => InputOutcome::Ignored,
            Key::CtrlZ => unreachable!(),
        };
        if let Some(before) = before {
            if self.text != before.0 {
                self.undo.push(before);
                if self.undo.len() > 100 {
                    self.undo.remove(0);
                }
            }
        }
        outcome
    }
}

/// A key the input area (and the pickers) know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    NewLine,
    Tab,
    BackTab,
    Help,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    ShiftLeft,
    ShiftRight,
    WordLeft,
    WordRight,
    Home,
    End,
    CtrlA,
    CtrlC,
    CtrlD,
    CtrlE,
    CtrlF,
    CtrlG,
    CtrlK,
    CtrlL,
    CtrlN,
    CtrlO,
    CtrlP,
    CtrlR,
    CtrlV,
    CtrlU,
    CtrlW,
    CtrlX,
    CtrlY,
    CtrlZ,
    AltP,
    AltUp,
    AltDown,
    Escape,
    KillLine,
    KillToStart,
    KillWord,
    KillWordForward,
    Yank,
    YankPop,
    PageUp,
    PageDown,
    /// Text pasted in at once (a bracketed paste).
    Paste(String),
}

/// One row of a picker: what it offers, and what it says beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub label: String,
    pub detail: String,
    /// The name of the rows below it, up to the next heading: shown, never picked.
    pub heading: bool,
}

impl Row {
    pub fn new(label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            detail: detail.into(),
            heading: false,
        }
    }

    pub fn heading(label: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            heading: true,
            ..Self::new(label, detail)
        }
    }
}

/// An arrow-key list: ↑/↓ move, Enter picks, Esc cancels, typing filters. Returns the picked row's index.
#[derive(Clone, Debug)]
pub struct SelectModal {
    pub title: String,
    pub subtitle: String,
    pub rows: Vec<Row>,
    pub filter: String,
    pub at: usize,
    pub filterable: bool,
    /// ("Use “{}”", detail): what was typed is offered as a row of its own when no label is exactly it, and
    /// returned as a [`Choice::Typed`] when picked.
    pub typed: Option<(String, String)>,
    /// {key: name}: a key that ends the question with ([`Choice::Action`], the row it was on, or None).
    pub actions: Vec<(char, String)>,
    pub keys: String,
    pub initial: usize,
}

/// What a picker answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    /// The index of the row picked.
    Row(usize),
    /// What was typed, when it was offered as a row of its own.
    Typed(String),
    /// One of the picker's own keys: its name, and the row it was on.
    Action(String, Option<usize>),
    /// Esc.
    Cancelled,
}

impl SelectModal {
    pub fn new(title: impl Into<String>, rows: Vec<Row>) -> Self {
        Self {
            title: title.into(),
            subtitle: String::new(),
            at: first_row(&rows, 0),
            rows,
            filter: String::new(),
            filterable: true,
            typed: None,
            actions: Vec::new(),
            keys: String::new(),
            initial: 0,
        }
    }

    pub fn initial(mut self, at: usize) -> Self {
        self.at = first_row(&self.rows, at.min(self.rows.len().saturating_sub(1)));
        self.initial = self.at;
        self
    }

    pub fn subtitle(mut self, text: impl Into<String>) -> Self {
        self.subtitle = text.into();
        self
    }

    pub fn typed(mut self, label: impl Into<String>, detail: impl Into<String>) -> Self {
        self.typed = Some((label.into(), detail.into()));
        self
    }

    pub fn action(mut self, key: char, name: impl Into<String>) -> Self {
        self.actions.push((key, name.into()));
        self
    }

    pub fn keys(mut self, keys: impl Into<String>) -> Self {
        self.keys = keys.into();
        self
    }

    pub fn unfiltered(mut self) -> Self {
        self.filterable = false;
        self
    }

    /// The index of the typed row (one past the rows).
    pub fn extra(&self) -> usize {
        self.rows.len()
    }

    /// Show other rows, at the one the same answer is at now (`at`), keeping what was typed.
    pub fn replace_rows(&mut self, rows: Vec<Row>, at: Option<usize>) {
        let typed = self.at == self.extra() && self.offered();
        self.at = first_row(&rows, at.unwrap_or(self.at).min(rows.len().saturating_sub(1)));
        self.rows = rows;
        if typed && self.offered() {
            self.at = self.extra();
        }
        let pickable = self.pickable();
        if !pickable.contains(&self.at) {
            self.at = pickable.first().copied().unwrap_or(0);
        }
    }

    pub fn offered(&self) -> bool {
        let q = self.filter.trim();
        !q.is_empty() && self.typed.is_some() && !self.rows.iter().any(|r| !r.heading && r.label == q)
    }

    /// Every row, the typed one included when it is offered.
    pub fn every(&self) -> Vec<Row> {
        let mut rows = self.rows.clone();
        if let (true, Some((label, detail))) = (self.offered(), &self.typed) {
            rows.push(Row::new(label.replace("{}", self.filter.trim()), detail.clone()));
        }
        rows
    }

    /// The indices of the rows the filter keeps, each group's under its heading. Typing a heading keeps its group.
    pub fn shown(&self) -> Vec<usize> {
        let q = self.filter.to_lowercase();
        let mut found: Vec<usize> = Vec::new();
        let mut heading: Option<(usize, bool)> = None;
        for (i, row) in self.rows.iter().enumerate() {
            let matches = row.label.to_lowercase().contains(&q);
            if row.heading {
                heading = Some((i, matches));
                if q.is_empty() {
                    found.push(i);
                }
            } else if matches || row.detail.to_lowercase().contains(&q) || heading.is_some_and(|(_, matches)| matches) {
                if let Some((at, _)) = heading.filter(|(at, _)| !found.contains(at)) {
                    found.push(at);
                }
                found.push(i);
            }
        }
        if self.offered() {
            found.push(self.extra());
        }
        found
    }

    /// The rows shown that can be picked.
    pub fn pickable(&self) -> Vec<usize> {
        self.shown()
            .into_iter()
            .filter(|i| self.rows.get(*i).is_none_or(|row| !row.heading))
            .collect()
    }

    pub fn visible(&self) -> Vec<Row> {
        let every = self.every();
        self.shown().into_iter().filter_map(|i| every.get(i).cloned()).collect()
    }

    pub fn move_by(&mut self, step: isize) {
        let shown = self.pickable();
        if shown.is_empty() {
            return;
        }
        let pos = shown.iter().position(|i| *i == self.at).unwrap_or(0) as isize;
        let next = (pos + step).clamp(0, shown.len() as isize - 1) as usize;
        self.at = shown[next];
    }

    /// A key: returns Some when the question is over.
    pub fn key(&mut self, key: Key) -> Option<Choice> {
        match key {
            Key::Up | Key::BackTab | Key::CtrlP => self.move_by(-1),
            Key::Down | Key::Tab | Key::CtrlN => self.move_by(1),
            Key::PageUp => self.move_by(-(MENU_ROWS as isize)),
            Key::PageDown => self.move_by(MENU_ROWS as isize),
            Key::Enter => {
                let shown = self.pickable();
                let at = if shown.contains(&self.at) {
                    Some(self.at)
                } else {
                    shown.first().copied()
                };
                return Some(match at {
                    Some(i) if i == self.extra() && self.offered() => Choice::Typed(self.filter.trim().to_string()),
                    Some(i) => Choice::Row(i),
                    None => Choice::Cancelled,
                });
            }
            Key::Escape | Key::CtrlC => return Some(Choice::Cancelled),
            Key::CtrlA | Key::CtrlD | Key::CtrlR => {
                let target = match key {
                    Key::CtrlA => 'a',
                    Key::CtrlD => 'd',
                    Key::CtrlR => 'r',
                    _ => unreachable!(),
                };
                if let Some((_, name)) = self.actions.iter().find(|(k, _)| *k == target) {
                    let shown = self.pickable();
                    let at = if shown.contains(&self.at) && self.at != self.extra() {
                        Some(self.at)
                    } else {
                        None
                    };
                    return Some(Choice::Action(name.clone(), at));
                }
                if key == Key::CtrlD {
                    return Some(Choice::Cancelled);
                }
            }
            Key::Backspace => {
                if let Some((at, _)) = self.filter.grapheme_indices(true).next_back() {
                    self.filter.truncate(at);
                }
                let shown = self.pickable();
                if !shown.contains(&self.at) {
                    if let Some(first) = shown.first() {
                        self.at = *first;
                    }
                }
            }
            Key::Char(c) => {
                if !self.filterable {
                    if let Some((_, name)) = self.actions.iter().find(|(k, _)| *k == c) {
                        let shown = self.pickable();
                        let at = if shown.contains(&self.at) && self.at != self.extra() {
                            Some(self.at)
                        } else {
                            None
                        };
                        return Some(Choice::Action(name.clone(), at));
                    }
                }
                if self.filterable {
                    self.filter.push(c);
                    let shown = self.pickable();
                    if !shown.contains(&self.at) {
                        if let Some(first) = shown.first() {
                            self.at = *first;
                        }
                    }
                }
            }
            _ => {}
        }
        None
    }
}

/// The first row from `at` on that can be picked, or the last one before it.
fn first_row(rows: &[Row], at: usize) -> usize {
    let pickable = |(i, row): (usize, &Row)| (!row.heading).then_some(i);
    let mut after = rows.iter().enumerate().skip(at);
    after
        .find_map(pickable)
        .or_else(|| rows.iter().enumerate().take(at).rev().find_map(pickable))
        .unwrap_or(0)
}

/// A line to type (`hidden`: shown as dots, its spaces dropped, as a key's are).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextModal {
    pub title: String,
    pub subtitle: String,
    pub default: String,
    pub hidden: bool,
    /// Enter on an empty line is an answer too.
    pub optional: bool,
    /// What was wrong with the last answer.
    pub problem: String,
    pub text: String,
    pub at: usize,
}

impl TextModal {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            subtitle: String::new(),
            default: String::new(),
            hidden: false,
            optional: false,
            problem: String::new(),
            text: String::new(),
            at: 0,
        }
    }

    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }

    pub fn problem(mut self, text: impl Into<String>) -> Self {
        self.problem = text.into();
        self
    }

    pub fn default_value(mut self, text: impl Into<String>) -> Self {
        self.default = text.into();
        self.text = self.default.clone();
        self.at = self.text.chars().count();
        self
    }

    pub fn subtitle(mut self, text: impl Into<String>) -> Self {
        self.subtitle = text.into();
        self
    }

    /// A line typed or pasted without being shown, a dot per character.
    pub fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }

    /// What it shows: the line, or a dot per character of it.
    pub fn shown(&self) -> String {
        if self.hidden {
            "•".repeat(self.text.graphemes(true).count())
        } else {
            self.text.clone()
        }
    }

    /// Enter returns the line (None when it is empty), Esc gives it up.
    pub fn key(&mut self, key: Key) -> Option<Option<String>> {
        match key {
            Key::Enter => {
                let text = if self.hidden {
                    self.text.chars().filter(|c| !c.is_whitespace()).collect::<String>()
                } else {
                    self.text.trim().to_string()
                };
                return Some(Some(text).filter(|t| self.optional || !t.is_empty()));
            }
            Key::Escape | Key::CtrlC | Key::CtrlD => return Some(None),
            Key::Char(c) if !self.hidden || !c.is_whitespace() => {
                let (byte, clamped) = char_byte_index(&self.text, self.at);
                self.text.insert(byte, c);
                self.at = clamped + 1;
            }
            Key::Backspace => {
                if self.at > 0 {
                    let (byte, clamped) = char_byte_index(&self.text, self.at);
                    if self.at == clamped {
                        if let Some(g) = self.text[..byte].graphemes(true).next_back() {
                            let g_len = g.len();
                            let g_chars = g.chars().count();
                            self.text.drain(byte - g_len..byte);
                            self.at = clamped.saturating_sub(g_chars);
                        }
                    }
                }
            }
            Key::Delete => {
                let (byte, _) = char_byte_index(&self.text, self.at);
                if byte < self.text.len() {
                    if let Some(g) = self.text[byte..].graphemes(true).next() {
                        let end = byte + g.len();
                        self.text.drain(byte..end);
                    }
                }
            }
            Key::Left => {
                let (byte, clamped) = char_byte_index(&self.text, self.at);
                if let Some(g) = self.text[..byte].graphemes(true).next_back() {
                    self.at = clamped.saturating_sub(g.chars().count());
                } else {
                    self.at = 0;
                }
            }
            Key::Right | Key::CtrlF => {
                let (byte, clamped) = char_byte_index(&self.text, self.at);
                if let Some(g) = self.text[byte..].graphemes(true).next() {
                    self.at = clamped + g.chars().count();
                } else {
                    self.at = clamped;
                }
            }
            Key::Home | Key::CtrlA => self.at = 0,
            Key::End | Key::CtrlE => self.at = self.text.chars().count(),
            Key::Paste(text) => {
                let text: String = if self.hidden {
                    text.chars().filter(|c| !c.is_whitespace()).collect()
                } else {
                    text.split_whitespace().collect::<Vec<_>>().join(" ")
                };
                let (byte, clamped) = char_byte_index(&self.text, self.at);
                let added = text.chars().count();
                self.text.insert_str(byte, &text);
                self.at = clamped + added;
            }
            _ => {}
        }
        None
    }
}

fn char_byte_index(text: &str, char_idx: usize) -> (usize, usize) {
    let mut count = 0usize;
    for (byte, _) in text.char_indices() {
        if count == char_idx {
            return (byte, count);
        }
        count += 1;
    }
    (text.len(), count)
}

/// The picker replaces the composer, with the transcript in the space above it.
pub fn draw_select_in_log(modal: &SelectModal, frame: &mut Frame, log: &mut ScreenLog, p: &Palette) {
    let screen = frame.area();
    let lines = select_lines(
        modal,
        screen.width as usize,
        screen.height.saturating_sub(2) as usize,
        p,
    );
    let area = modal_area(frame, log, p, lines.len());
    frame.render_widget(Paragraph::new(lines), area);
}

fn modal_area(frame: &mut Frame, log: &mut ScreenLog, p: &Palette, rows: usize) -> Rect {
    let screen = frame.area();
    let height = rows.min(screen.height as usize) as u16;
    let y = screen.bottom().saturating_sub(height);
    log.reflow(screen.width as usize);
    log.draw(
        frame,
        Rect::new(
            screen.x,
            screen.y,
            screen.width,
            y.saturating_sub(screen.y).saturating_sub(1),
        ),
        p,
    );
    Rect::new(screen.x, y, screen.width, height)
}

fn select_lines(modal: &SelectModal, columns: usize, height: usize, p: &Palette) -> Vec<Line<'static>> {
    let every = modal.every();
    let shown = modal.shown();
    let pickable = modal.pickable();
    let nth = pickable.iter().position(|i| *i == modal.at).map_or(0, |n| n + 1);
    let grouped = every.iter().any(|row| row.heading);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let title_style = Style::default().fg(p.text.to_color()).add_modifier(Modifier::BOLD);
    lines.push(Line::from(Span::styled(
        format!(" {}", fit(&modal.title, columns.saturating_sub(2).max(8))),
        title_style,
    )));
    for para in modal.subtitle.lines() {
        for line in style::wrap_text(para.trim(), columns.saturating_sub(2).max(8)) {
            lines.push(Line::from(Span::styled(
                format!(" {line}"),
                Style::default().fg(p.dim.to_color()),
            )));
        }
    }
    lines.push(Line::default());
    if shown.is_empty() {
        lines.push(Line::from(Span::styled(
            "   nothing matches",
            Style::default().fg(p.dim.to_color()),
        )));
    }
    let pos = shown.iter().position(|i| *i == modal.at).unwrap_or(0);
    // Groups are there to be compared, so a tall screen shows more of them at once.
    let rows_shown = if grouped {
        height
            .saturating_sub(lines.len() + 8)
            .clamp(PICKER_ROWS, 2 * PICKER_ROWS)
    } else {
        PICKER_ROWS
    };
    let start = pos
        .saturating_sub(rows_shown / 2)
        .min(shown.len().saturating_sub(rows_shown));
    let room = columns.saturating_sub(4).max(12);
    let label_max = shown
        .iter()
        .filter_map(|i| every.get(*i))
        .filter(|r| !r.heading)
        .map(|r| style::width(&r.label))
        .max()
        .unwrap_or(0);
    let detail_max = shown
        .iter()
        .filter_map(|i| every.get(*i))
        .filter(|r| !r.heading)
        .map(|r| style::width(&r.detail))
        .max()
        .unwrap_or(0);
    let short = every.len() <= PICKER_SHORT;
    let stacked = detail_max > 0 && short && (label_max + 2 + detail_max > room || label_max > PICKER_LABEL);
    let label_w = label_max.min(if stacked || detail_max == 0 {
        room
    } else {
        room.saturating_sub(14).max(10)
    });
    let detail_w = if stacked {
        0
    } else {
        detail_max.min(room.saturating_sub(label_w).saturating_sub(2))
    };
    let dim = Style::default().fg(p.dim.to_color());
    let accent = Style::default().fg(p.accent.to_color()).add_modifier(Modifier::BOLD);
    let band = Style::default().bg(p.band.to_color());
    let heading = |row: &Row| {
        let name = fit(&row.label, columns.saturating_sub(2));
        let left = columns.saturating_sub(style::width(&name) + 5);
        let mut spans = vec![Span::styled(
            format!(" {name}"),
            Style::default().add_modifier(Modifier::BOLD),
        )];
        if !row.detail.is_empty() && left > 3 {
            spans.push(Span::styled(format!(" · {}", fit(&row.detail, left)), dim));
        }
        Line::from(spans)
    };
    // A list that starts inside a group still says which.
    if let Some(&first) = shown
        .get(start)
        .filter(|i| every.get(**i).is_some_and(|row| !row.heading))
    {
        if let Some(row) = every[..first]
            .iter()
            .rev()
            .find(|row| row.heading && !row.label.is_empty())
        {
            lines.push(heading(row));
        }
    }
    for (n, i) in shown.iter().skip(start).take(rows_shown).enumerate() {
        let Some(row) = every.get(*i) else { continue };
        if row.heading {
            // Without a name it only sets the rows below it apart.
            if n > 0 {
                lines.push(Line::default());
            }
            if !row.label.is_empty() {
                lines.push(heading(row));
            }
            continue;
        }
        let selected = *i == modal.at;
        let base = if selected { accent } else { Style::default() };
        let base = if selected { base.patch(band) } else { base };
        let detail_style = if selected {
            Style::default().fg(p.accent.to_color()).patch(band)
        } else {
            dim
        };
        let marker = if selected { " ❯ " } else { "   " };
        let wrapped = if short {
            style::wrap_text(&row.label, label_w)
        } else {
            vec![fit(&row.label, label_w)]
        };
        let first = wrapped.first().map(String::as_str).unwrap_or("");
        let mut spans = vec![
            Span::styled(marker, if selected { detail_style } else { Style::default() }),
            Span::styled(pad(first, label_w), base),
        ];
        if detail_w > 0 {
            spans.push(Span::styled(
                format!("  {}", pad(&fit(&row.detail, detail_w), detail_w)),
                detail_style,
            ));
        }
        let used: usize = spans.iter().map(|s| style::width(&s.content)).sum();
        if selected && used < columns {
            spans.push(Span::styled(" ".repeat(columns - used), band));
        }
        lines.push(Line::from(spans));
        for extra in wrapped.iter().skip(1) {
            lines.push(Line::styled(
                pad(&format!("   {extra}"), if selected { columns } else { 0 }),
                base,
            ));
        }
        if stacked {
            for extra in style::wrap_text(&row.detail, room.saturating_sub(2))
                .into_iter()
                .filter(|s| !s.is_empty())
            {
                lines.push(Line::styled(
                    pad(&format!("     {extra}"), if selected { columns } else { 0 }),
                    detail_style,
                ));
            }
        }
    }
    if shown.len() > rows_shown {
        lines.push(Line::from(Span::styled(format!("   {nth} of {}", pickable.len()), dim)));
    }
    let mut hint = "↑↓ move · enter select · esc cancel".to_string();
    if !modal.keys.is_empty() {
        hint.push_str(&format!(" · {}", modal.keys));
    }
    if modal.filterable {
        if modal.filter.is_empty() {
            hint.push_str(" · type to filter");
        } else {
            hint.push_str(&format!(" · filter: {}", modal.filter));
        }
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        format!(" {}", fit(&hint, columns.saturating_sub(2).max(8))),
        dim,
    )));
    if lines.len() <= height {
        return lines;
    }
    // Keep the selected row and cancel key in view when descriptions take too much space.
    lines.truncate(1);
    let room = columns.saturating_sub(2).max(1);
    if !modal.subtitle.is_empty() && height >= 6 {
        lines.push(Line::styled(
            format!(
                " {}",
                fit(&modal.subtitle.split_whitespace().collect::<Vec<_>>().join(" "), room)
            ),
            dim,
        ));
    }
    let count = height.saturating_sub(lines.len() + 2).max(1);
    let start = pos.saturating_sub(count / 2).min(shown.len().saturating_sub(count));
    for &i in shown.iter().skip(start).take(count) {
        if every[i].heading {
            lines.push(heading(&every[i]));
            continue;
        }
        let selected = i == modal.at;
        lines.push(Line::from(vec![
            Span::styled(
                if selected { " ❯ " } else { "   " },
                if selected { accent } else { Style::default() },
            ),
            Span::styled(
                fit(&every[i].label, columns.saturating_sub(4)),
                if selected { accent } else { Style::default() },
            ),
        ]));
    }
    if shown.is_empty() {
        lines.push(Line::styled("   nothing matches", dim));
    }
    if height >= 4 {
        lines.push(Line::styled(format!(" {nth} of {}", pickable.len()), dim));
    }
    if height >= 2 {
        lines.truncate(height - 1);
        lines.push(Line::styled(format!(" {}", fit(&hint, room)), dim));
    }
    lines
}

pub fn draw_text_in_log(modal: &TextModal, frame: &mut Frame, log: &mut ScreenLog, p: &Palette) {
    let area = frame.area();
    let width = area.width as usize;
    let mut lines = vec![Line::from(Span::styled(
        format!(" {}", fit(&modal.title, width.saturating_sub(2).max(8))),
        Style::default().fg(p.text.to_color()).add_modifier(Modifier::BOLD),
    ))];
    for para in modal.subtitle.lines() {
        for line in style::wrap_text(para.trim(), width.saturating_sub(2).max(8)) {
            lines.push(Line::from(Span::styled(
                format!(" {line}"),
                Style::default().fg(p.dim.to_color()),
            )));
        }
    }
    if !modal.problem.is_empty() {
        for line in style::wrap_text(&modal.problem, width.saturating_sub(2).max(8)) {
            lines.push(Line::styled(format!(" {line}"), Style::default().fg(p.err.to_color())));
        }
    }
    lines.truncate((area.height as usize).saturating_sub(3).max(1));
    let answer_row = lines.len() as u16;
    let shown = modal.shown();
    let before: String = if modal.hidden {
        "•".repeat(
            modal.text[..modal
                .text
                .char_indices()
                .nth(modal.at)
                .map_or(modal.text.len(), |(i, _)| i)]
                .graphemes(true)
                .count(),
        )
    } else {
        modal.text.chars().take(modal.at).collect()
    };
    let cursor_cells = UnicodeWidthStr::width(before.as_str());
    let room = width.saturating_sub(3).max(1);
    let mut skip_cells = cursor_cells.saturating_sub(room.saturating_sub(1));
    let mut skipped = 0;
    let mut shown_tail = String::new();
    for g in shown.graphemes(true) {
        let cells = UnicodeWidthStr::width(g);
        if skip_cells > 0 {
            skip_cells = skip_cells.saturating_sub(cells);
            skipped += cells;
        } else {
            shown_tail.push_str(g);
        }
    }
    lines.push(Line::from(vec![
        Span::styled(
            " › ",
            Style::default().fg(p.accent.to_color()).add_modifier(Modifier::BOLD),
        ),
        Span::styled(fit(&shown_tail, room), Style::default().fg(p.text.to_color())),
    ]));
    let count = if modal.hidden && !modal.text.is_empty() {
        format!("{} characters · ", modal.text.chars().count())
    } else {
        String::new()
    };
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        format!(
            " {count}enter {} · esc cancel",
            if modal.hidden { "save" } else { "done" }
        ),
        Style::default().fg(p.dim.to_color()),
    )));
    let area = modal_area(frame, log, p, lines.len());
    frame.render_widget(Paragraph::new(lines), area);
    if answer_row < area.height && area.width > 3 {
        let x = area.x
            + 3
            + cursor_cells
                .saturating_sub(skipped)
                .min(area.width.saturating_sub(4) as usize) as u16;
        frame.set_cursor_position((x, area.y + answer_row));
    }
}

/// Rows of a picker shown at once.
pub const PICKER_ROWS: usize = 10;
/// A list this short is shown whole, wrapped if need be.
pub const PICKER_SHORT: usize = 6;
/// Cells: beside labels longer than this, details drift too far.
pub const PICKER_LABEL: usize = 36;

/// `$VISUAL` or `$EDITOR` (else nano or vi) on `path`, told to put the cursor at the end of `text` where its
/// command line takes a place to start at: going on from where the input left off.
pub fn editor_command(path: &str, text: &str) -> Vec<String> {
    let raw = std::env::var("VISUAL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| {
            if drakon_core::process::which("nano").is_some() {
                "nano".to_string()
            } else {
                "vi".to_string()
            }
        });
    let mut argv: Vec<String> = shlex_words(&raw);
    if argv.is_empty() {
        argv.push("vi".to_string());
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let line = lines.len();
    let col = lines.last().map(|l| l.chars().count()).unwrap_or(0) + 1;
    let found = drakon_core::process::which(&argv[0]);
    let resolved = found
        .map(|p| p.canonicalize().unwrap_or(p))
        .unwrap_or_else(|| std::path::PathBuf::from(&argv[0]));
    let base = resolved
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| argv[0].clone());
    let name = base.split('.').next().unwrap_or(&base).to_string();
    if matches!(name.as_str(), "vim" | "nvim" | "gvim" | "mvim") {
        argv.push("+normal! G$".to_string());
    } else if matches!(name.as_str(), "vi" | "nvi" | "pico") {
        argv.push(format!("+{line}"));
    } else if matches!(name.as_str(), "nano" | "rnano") {
        argv.push(format!("+{line},{col}"));
    } else if matches!(name.as_str(), "emacs" | "emacsclient" | "micro") {
        argv.push(format!("+{line}:{col}"));
    }
    argv.push(path.to_string());
    argv
}

/// Split a shell command line into words, respecting quotes and backslashes (a small `shlex.split`).
fn shlex_words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut has = false;
    let mut chars = text.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else {
                    cur.push(c);
                }
            }
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                    has = true;
                } else if c == '\\' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                        has = true;
                    }
                } else if c.is_whitespace() {
                    if has {
                        out.push(std::mem::take(&mut cur));
                        has = false;
                    }
                } else {
                    cur.push(c);
                    has = true;
                }
            }
        }
    }
    if has {
        out.push(cur);
    }
    out
}

/// How many days back before falling back to a calendar date (Python `tui.ago` uses 30 days).
pub const AGO_DAYS_LIMIT: u64 = 30 * 86400;

/// How long ago from an epoch timestamp: "just now", "4m ago", "yesterday", "5d ago", or "YYYY-MM-DD" past 30 days.
pub fn ago_epoch(ts: f64, now: f64) -> String {
    let s = (now - ts).max(0.0) as u64;
    if s < 60 {
        "just now".to_string()
    } else if s < 3600 {
        format!("{}m ago", s / 60)
    } else if s < 86400 {
        format!("{}h ago", s / 3600)
    } else if s < 2 * 86400 {
        "yesterday".to_string()
    } else if s < AGO_DAYS_LIMIT {
        format!("{}d ago", s / 86400)
    } else {
        chrono::DateTime::from_timestamp(ts as i64, 0)
            .map(|dt| dt.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| format!("{}d ago", s / 86400))
    }
}

/// "3s", "2m 05s", "1h 04m".
pub fn duration(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, s % 3600 / 60)
    }
}

/// One row of the user's status line: ANSI colours kept, other control sequences and control characters removed,
/// clipped to `width` cells and never wrapped.
pub fn status_spans(text: &str, width: usize) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    // The last carriage-return segment stays on the row; tabs stop at 4 visible columns.
    let line = text.rsplit('\r').next().unwrap_or("");
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut style = Style::default();
    let mut buf = String::new();
    let mut used = 0usize;
    let flush = |out: &mut Vec<Span<'static>>, buf: &mut String, style: Style| {
        if !buf.is_empty() {
            out.push(Span::styled(std::mem::take(buf), style));
        }
    };
    let mut rest = line;
    while !rest.is_empty() {
        if let Some(after_esc) = rest.strip_prefix('\x1b') {
            rest = match after_esc.chars().next() {
                Some('[') => {
                    let seq = &after_esc[1..];
                    let mut end_idx = seq.len();
                    for (i, c) in seq.char_indices() {
                        if ('@'..='~').contains(&c) {
                            end_idx = i + c.len_utf8();
                            if c == 'm' {
                                flush(&mut out, &mut buf, style);
                                apply_sgr(&seq[..i], &mut style);
                            }
                            break;
                        }
                    }
                    &seq[end_idx..]
                }
                // OSC, DCS, APC, PM, SOS: skip until BEL or ST (ESC \).
                Some(']' | 'P' | '_' | '^' | 'X') => {
                    let seq = &after_esc[1..];
                    let mut end_idx = seq.len();
                    let mut iter = seq.char_indices().peekable();
                    while let Some((i, c)) = iter.next() {
                        if c == '\x07' {
                            end_idx = i + 1;
                            break;
                        }
                        if c == '\x1b' && iter.peek().is_some_and(|&(_, next)| next == '\\') {
                            let (j, _) = iter.next().unwrap();
                            end_idx = j + 1;
                            break;
                        }
                    }
                    &seq[end_idx..]
                }
                // Intermediate bytes run up to a final one, as in the `ESC ( B` that `tput sgr0` prints.
                Some(c) if (' '..='/').contains(&c) => {
                    let mut end_idx = after_esc.len();
                    for (i, ch) in after_esc.char_indices() {
                        if !(' '..='/').contains(&ch) {
                            end_idx = i + ch.len_utf8();
                            break;
                        }
                    }
                    &after_esc[end_idx..]
                }
                Some(c) => &after_esc[c.len_utf8()..],
                None => "",
            };
            continue;
        }
        if let Some(after_tab) = rest.strip_prefix('\t') {
            let spaces = 4 - used % 4;
            let take = spaces.min(width.saturating_sub(used));
            if take == 0 {
                break;
            }
            buf.extend(std::iter::repeat_n(' ', take));
            used += take;
            rest = after_tab;
            if used >= width {
                break;
            }
            continue;
        }
        let ch = rest.chars().next().unwrap();
        if ch.is_control() {
            rest = &rest[ch.len_utf8()..];
            continue;
        }
        let grapheme = rest.graphemes(true).next().unwrap();
        let w = UnicodeWidthStr::width(grapheme);
        if used + w > width {
            break;
        }
        buf.push_str(grapheme);
        used += w;
        rest = &rest[grapheme.len()..];
    }
    flush(&mut out, &mut buf, style);
    out
}

fn apply_sgr(params: &str, style: &mut Style) {
    use ratatui::style::{Color, Modifier};
    let parts: Vec<i64> = params.split(';').map(|p| p.parse::<i64>().unwrap_or(0)).collect();
    if parts.is_empty() {
        *style = Style::default();
        return;
    }
    let mut i = 0;
    while i < parts.len() {
        match parts[i] {
            0 => *style = Style::default(),
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            7 => *style = style.add_modifier(Modifier::REVERSED),
            9 => *style = style.add_modifier(Modifier::CROSSED_OUT),
            22 => *style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            27 => *style = style.remove_modifier(Modifier::REVERSED),
            29 => *style = style.remove_modifier(Modifier::CROSSED_OUT),
            n @ 30..=37 => *style = style.fg(ansi_color(n - 30)),
            39 => *style = style.fg(Color::Reset),
            n @ 40..=47 => *style = style.bg(ansi_color(n - 40)),
            49 => *style = style.bg(Color::Reset),
            n @ 90..=97 => *style = style.fg(ansi_color(n - 90 + 8)),
            n @ 100..=107 => *style = style.bg(ansi_color(n - 100 + 8)),
            38 | 48 => {
                let fg = parts[i] == 38;
                let color = match parts.get(i + 1).copied() {
                    Some(5) => {
                        let idx = parts.get(i + 2).copied().unwrap_or(0).clamp(0, 255) as u8;
                        i += 2;
                        Color::Indexed(idx)
                    }
                    Some(2) => {
                        let r = parts.get(i + 2).copied().unwrap_or(0).clamp(0, 255) as u8;
                        let g = parts.get(i + 3).copied().unwrap_or(0).clamp(0, 255) as u8;
                        let b = parts.get(i + 4).copied().unwrap_or(0).clamp(0, 255) as u8;
                        i += 4;
                        Color::Rgb(r, g, b)
                    }
                    _ => {
                        i += 1;
                        continue;
                    }
                };
                *style = if fg { style.fg(color) } else { style.bg(color) };
            }
            _ => {}
        }
        i += 1;
    }
}

fn ansi_color(index: i64) -> ratatui::style::Color {
    use ratatui::style::Color;
    match index {
        0 => Color::Black,
        1 => Color::Red,
        2 => Color::Green,
        3 => Color::Yellow,
        4 => Color::Blue,
        5 => Color::Magenta,
        6 => Color::Cyan,
        7 => Color::Gray,
        8 => Color::DarkGray,
        9 => Color::LightRed,
        10 => Color::LightGreen,
        11 => Color::LightYellow,
        12 => Color::LightBlue,
        13 => Color::LightMagenta,
        14 => Color::LightCyan,
        _ => Color::White,
    }
}

/// The frame of the input screen: the log above, then the thread's live end, the input, and the footer.
pub struct InputScreen<'a> {
    pub palette: &'a Palette,
    pub log: &'a mut ScreenLog,
    pub input: &'a InputArea,
    pub searching: bool,
    pub activity: Vec<Span<'a>>,
    pub busy: bool,
    pub slam: Option<&'a Slam>,
    pub bar_origin: (usize, usize),
    pub bar_kind: MeterKind,
    pub model: String,
    pub level: Option<f64>,
    pub hint: Vec<Span<'a>>,
    pub menu: Vec<Row>,
    pub menu_at: usize,
    pub help: bool,
    pub help_page: usize,
    /// The user's status line, shown on one row above the footer.
    pub status_line: Option<&'a str>,
}

impl<'a> InputScreen<'a> {
    /// The whole screen: the log (scrolled to the newest), the stage while a slam plays, the input between its
    /// rules, the menu or help, and the footer. Returns the row of the input's top rule.
    pub fn draw(&mut self, frame: &mut Frame) -> u16 {
        self.draw_with_footer(frame, None)
    }

    pub(crate) fn draw_with_footer(&mut self, frame: &mut Frame, footer: Option<&mut Footer>) -> u16 {
        let area = frame.area();
        let width = area.width as usize;
        self.log.reflow(width);
        self.input.wrap_width.set(width.saturating_sub(2).max(1));
        let (input_lines, cursor_row, cursor_col) = self.input_layout(width);
        let input_height = input_lines.len().clamp(1, 12);
        let stage_height = if self.slam.is_some() {
            meter::STAGE_ROWS as u16
        } else {
            0
        };
        let separator = if self.busy {
            Line::styled(" ┆", Style::default().fg(self.palette.rule.to_color()))
        } else {
            Line::default()
        };
        let mut activity = vec![separator];
        if self.busy && self.slam.is_none() {
            activity.extend(
                self.activity
                    .split(|span| span.content == "\n")
                    .map(|line| Line::from(line.to_vec())),
            );
            activity.push(Line::default());
        }
        let activity_height = activity.len().min(u16::MAX as usize) as u16;
        let menu_height = if self.help {
            help_page_layout(width, area.height as usize, self.busy).1 as u16
        } else if !self.menu.is_empty() {
            (self.menu.len().min(MENU_ROWS) + usize::from(self.menu.len() > MENU_ROWS)) as u16
        } else {
            0
        };
        let mode = footer.as_deref().map_or(FooterStyle::Compact, |footer| footer.style);
        let footer_height = if menu_height > 0 || self.help {
            0
        } else if mode == FooterStyle::Detailed && area.height >= 8 {
            2
        } else {
            1
        };
        let status_height = if footer_height > 0 && self.status_line.is_some_and(|s| !s.is_empty()) {
            1
        } else {
            0
        };
        let fixed = 2u16
            .saturating_add(input_height as u16)
            .saturating_add(stage_height)
            .saturating_add(activity_height)
            .saturating_add(menu_height)
            .saturating_add(status_height)
            .saturating_add(footer_height);
        let log_height = area.height.saturating_sub(fixed).max(1);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(log_height),
                Constraint::Length(activity_height),
                Constraint::Length(stage_height),
                Constraint::Length(1),
                Constraint::Length(input_height as u16),
                Constraint::Length(1),
                Constraint::Length(menu_height),
                Constraint::Length(status_height),
                Constraint::Length(footer_height),
            ])
            .split(area);

        self.log.draw(frame, chunks[0], self.palette);
        if activity_height > 0 {
            frame.render_widget(Paragraph::new(activity), chunks[1]);
        }

        if let Some(slam) = self.slam {
            let rows = meter::stage(
                slam,
                width,
                self.palette,
                self.bar_origin,
                Instant::now(),
                self.bar_kind,
            );
            let stage_area = chunks[2];
            let buf = frame.buffer_mut();
            let mut encode_buf = [0u8; 4];
            for (dy, row) in rows.into_iter().take(stage_area.height as usize).enumerate() {
                let y = stage_area.y + dy as u16;
                for (dx, cell) in row.into_iter().take(stage_area.width as usize).enumerate() {
                    let x = stage_area.x + dx as u16;
                    let sym = cell.ch.encode_utf8(&mut encode_buf);
                    buf[(x, y)].set_symbol(sym).set_style(cell.style());
                }
            }
        }

        let rule = Style::default().fg(self.palette.rule.to_color());
        let shell = !self.searching && self.input.text().starts_with('!');
        let rule = if shell {
            Style::default().fg(self.palette.shell.to_color())
        } else {
            rule
        };
        frame.render_widget(
            Block::default()
                .borders(Borders::TOP | Borders::BOTTOM)
                .border_style(rule),
            Rect {
                x: chunks[3].x,
                y: chunks[3].y,
                width: chunks[3].width,
                height: chunks[3].height + chunks[4].height + chunks[5].height,
            },
        );

        let inner = chunks[4];
        let visible = inner.height as usize;
        let first = cursor_row.saturating_add(1).saturating_sub(visible);
        frame.render_widget(
            Paragraph::new(input_lines.into_iter().skip(first).collect::<Vec<_>>()),
            inner,
        );
        if !self.help && inner.width > 0 && inner.height > 0 && cursor_row >= first {
            let x = inner
                .x
                .saturating_add(cursor_col.min(inner.width.saturating_sub(1) as usize) as u16);
            let y = inner.y.saturating_add((cursor_row - first) as u16);
            if y < inner.bottom() {
                frame.set_cursor_position((x, y));
            }
        }

        if menu_height > 0 {
            let lines = if self.help {
                self.help_lines(width, area.height as usize)
            } else {
                self.menu_lines(width)
            };
            frame.render_widget(Paragraph::new(lines), chunks[6]);
        }
        if status_height > 0 {
            let spans = status_spans(self.status_line.unwrap_or(""), width);
            frame.render_widget(Paragraph::new(Line::from(spans)), chunks[7]);
        }
        if let Some(details) = footer.filter(|_| footer_height == 2) {
            let row = chunks[8];
            if row.height == 2 {
                frame.render_widget(details.heading(self, width), Rect::new(row.x, row.y, row.width, 1));
                frame.render_widget(details.counters(self, width), Rect::new(row.x, row.y + 1, row.width, 1));
            } else if row.height == 1 {
                frame.render_widget(details.counters(self, width), row);
            }
        } else if footer_height > 0 {
            frame.render_widget(self.footer(width, mode == FooterStyle::Minimal), chunks[8]);
        }
        chunks[3].y
    }

    /// Lay out text and cursor together so wrapping and scrolling use the same cell widths.
    fn input_layout(&self, width: usize) -> (Vec<Line<'a>>, usize, usize) {
        let text = self.input.text();
        if self.searching {
            let label = "⌕ search: ";
            let before = self.input.text_before_cursor();
            let available = width.saturating_sub(style::width(label)).max(1);
            let cursor = style::width(&before);
            let start = cursor.saturating_sub(available.saturating_sub(1));
            let line = Line::from(vec![
                Span::styled(
                    "⌕ ",
                    Style::default()
                        .fg(self.palette.accent.to_color())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("search: ", Style::default().fg(self.palette.dim.to_color())),
                Span::raw(style::cells(&text, start, start + available)),
            ]);
            return (vec![line], 0, style::width(label) + cursor.saturating_sub(start));
        }
        let bang_count = shell_bangs(&text);
        let room = width.max(1);
        let accent = Style::default()
            .fg(self.palette.accent.to_color())
            .add_modifier(Modifier::BOLD);
        let shell = Style::default()
            .fg(self.palette.shell.to_color())
            .add_modifier(Modifier::BOLD);
        let placeholder_ranges: Vec<(usize, usize)> = placeholder_re()
            .find_iter(&text)
            .map(|m| (text[..m.start()].chars().count(), text[..m.end()].chars().count()))
            .collect();
        let selection = self.input.selection();
        let normal_style = Style::default().fg(self.palette.text.to_color());
        let pill_style = Style::default()
            .fg(self.palette.accent.to_color())
            .bg(self.palette.band.to_color());
        let mut rows = vec![if bang_count == 0 {
            vec![("› ".to_string(), accent)]
        } else {
            Vec::new()
        }];
        let mut row = 0usize;
        let mut col = if bang_count == 0 { 2 } else { 0 };
        let mut char_pos = 0usize;
        let mut cursor = (0, col);
        for grapheme in text.graphemes(true) {
            if char_pos == self.input.cursor() {
                cursor = (row, col);
            }
            if grapheme == "\n" {
                rows.push(vec![("  ".to_string(), Style::default())]);
                row += 1;
                col = 2;
            } else {
                let is_bang = char_pos < bang_count;
                let add_space = is_bang && char_pos + 1 == bang_count;
                let cell_width = UnicodeWidthStr::width(grapheme) + usize::from(add_space);
                if !is_bang && col > 2 && col + cell_width > room {
                    rows.push(vec![("  ".to_string(), Style::default())]);
                    row += 1;
                    col = 2;
                    if char_pos == self.input.cursor() {
                        cursor = (row, col);
                    }
                }
                let in_pill = placeholder_ranges.iter().any(|&(s, e)| char_pos >= s && char_pos < e);
                let mut style = if is_bang {
                    shell
                } else if in_pill {
                    pill_style
                } else {
                    normal_style
                };
                if let Some((sel_start, sel_end)) = selection {
                    if char_pos >= sel_start && char_pos < sel_end {
                        style = style.add_modifier(Modifier::REVERSED);
                    }
                }
                if let Some((last_text, last_style)) = rows[row].last_mut() {
                    if *last_style == style {
                        last_text.push_str(grapheme);
                    } else {
                        rows[row].push((grapheme.to_string(), style));
                    }
                } else {
                    rows[row].push((grapheme.to_string(), style));
                }
                if add_space {
                    rows[row].push((" ".to_string(), shell));
                }
                col += cell_width;
            }
            char_pos += grapheme.chars().count();
        }
        if char_pos == self.input.cursor() {
            cursor = (row, col);
        }
        if cursor.1 >= room && room > 2 {
            if cursor.0 + 1 == rows.len() {
                rows.push(vec![("  ".to_string(), Style::default())]);
            }
            cursor = (cursor.0 + 1, 2);
        }
        if text.is_empty() {
            let placeholder = if self.busy {
                "Write to the model; it reads this before its next step"
            } else {
                "Ask anything · / commands · @ files"
            };
            let dim = Style::default().fg(self.palette.dim.to_color());
            let wrapped = style::wrap_text(placeholder, width.saturating_sub(2).max(1));
            for (i, line) in wrapped.into_iter().enumerate() {
                if i == 0 {
                    rows[0].push((line, dim));
                } else {
                    rows.push(vec![(format!("  {line}"), dim)]);
                }
            }
        }
        let lines = rows
            .into_iter()
            .map(|row| {
                Line::from(
                    row.into_iter()
                        .map(|(piece, style)| Span::styled(piece, style))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        (lines, cursor.0, cursor.1)
    }

    fn menu_lines(&self, width: usize) -> Vec<Line<'a>> {
        let start = (self.menu_at.saturating_sub(MENU_ROWS / 2)).min(self.menu.len().saturating_sub(MENU_ROWS));
        let label_w = self
            .menu
            .iter()
            .map(|r| style::width(&r.label))
            .max()
            .unwrap_or(0)
            .saturating_add(3)
            .min(40)
            .min(width.saturating_sub(4).max(10));
        let mut out = Vec::new();
        for (i, row) in self.menu.iter().enumerate().skip(start).take(MENU_ROWS) {
            let selected = i == self.menu_at;
            let mut spans = vec![Span::styled(
                if selected { " ❯ " } else { "   " },
                Style::default().fg(self.palette.accent.to_color()),
            )];
            let label_style = if selected {
                Style::default()
                    .fg(self.palette.accent.to_color())
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            spans.push(Span::styled(pad(&fit(&row.label, label_w - 1), label_w), label_style));
            if !row.detail.is_empty() && width.saturating_sub(label_w + 4) >= 12 {
                spans.push(Span::styled(
                    fit(&row.detail, width - label_w - 4),
                    Style::default().fg(if selected {
                        self.palette.accent
                    } else {
                        self.palette.dim
                    }
                    .to_color()),
                ));
            }
            out.push(Line::from(spans));
        }
        if self.menu.len() > MENU_ROWS {
            out.push(Line::from(Span::styled(
                format!("   {} of {} · ↑↓ for more", self.menu_at + 1, self.menu.len()),
                Style::default().fg(self.palette.dim.to_color()),
            )));
        }
        out
    }

    fn help_lines(&self, width: usize, height: usize) -> Vec<Line<'a>> {
        let (capacity, rows, pages) = help_page_layout(width, height, self.busy);
        let page = self.help_page.min(pages - 1);
        let mut shown = shortcut_lines(SHORTCUTS, width, self.palette, 1)
            .into_iter()
            .skip(page * capacity)
            .take(capacity)
            .collect::<Vec<_>>();
        if pages > 1 && rows > capacity {
            shown.push(Line::styled(
                format!(" {}/{} · ↑↓ more · esc close", page + 1, pages),
                Style::default().fg(self.palette.dim.to_color()),
            ));
        }
        shown
    }

    /// A single row for compact and minimal mode. Drop hints before the context percentage.
    fn footer(&self, width: usize, minimal: bool) -> Line<'a> {
        let dim = Style::default().fg(self.palette.dim.to_color());
        let flash = self.searching
            || self
                .hint
                .first()
                .is_some_and(|span| span.style.fg == Some(self.palette.warn.to_color()));
        let context = self
            .level
            .map(|n| format!("CTX {}%", (100.0 * n).round_ties_even() as i64))
            .unwrap_or_default();
        let model = format!("  {}", self.model);
        let right = context;
        let hint_width = self.hint.iter().map(Span::width).sum::<usize>() + 3;
        let model_width = style::width(&model);
        let free = width.saturating_sub(model_width + style::width(&right) + 4);
        let show_hint = (!minimal || flash) && !self.hint.is_empty() && hint_width <= free;
        if flash && !show_hint {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(self.hint.iter().cloned());
            return Line::from(spans);
        }
        if model_width + style::width(&right) + 4 > width {
            return Line::styled(fit(&model, width.saturating_sub(2)), dim);
        }
        let mut left = vec![Span::styled(model, dim)];
        if show_hint {
            left.push(Span::raw("   "));
            left.extend(self.hint.iter().cloned());
        }
        crate::footer::join(width, left, vec![Span::styled(right, dim), Span::raw("  ")])
    }
}

fn strip_ascii_prefix<'a>(slice: &'a [char], prefix: &str) -> Option<&'a [char]> {
    if slice.len() < prefix.len() {
        return None;
    }
    for (ch, byte) in slice.iter().zip(prefix.bytes()) {
        if *ch != byte as char {
            return None;
        }
    }
    Some(&slice[prefix.len()..])
}

fn is_placeholder_slice(slice: &[char]) -> bool {
    let Some(inner) = slice.strip_prefix(&['[']).and_then(|s| s.strip_suffix(&[']'])) else {
        return false;
    };
    if let Some(rest) = strip_ascii_prefix(inner, "Image #") {
        return !rest.is_empty() && rest.iter().all(|c| c.is_ascii_digit());
    }
    if let Some(rest) = strip_ascii_prefix(inner, "Pasted text #") {
        let digits1 = rest.iter().take_while(|c| c.is_ascii_digit()).count();
        if digits1 == 0 {
            return false;
        }
        if let Some(rest) = strip_ascii_prefix(&rest[digits1..], " +") {
            let digits2 = rest.iter().take_while(|c| c.is_ascii_digit()).count();
            if digits2 == 0 {
                return false;
            }
            return strip_ascii_prefix(&rest[digits2..], " lines") == Some(&[]);
        }
    }
    false
}

fn shortcut_columns(keys: &[(&str, &str)], width: usize) -> (usize, usize, usize) {
    let key_width = keys.iter().map(|(key, _)| style::width(key)).max().unwrap_or(0) + 1;
    let description_width = keys.iter().map(|(_, text)| style::width(text)).max().unwrap_or(0) + 1;
    let columns = (width.saturating_sub(1) / (2 + key_width + description_width)).clamp(1, 3);
    (columns, key_width, description_width)
}

/// A grid of shortcuts in column order, filled down before filling across.
pub(crate) fn shortcut_lines(
    keys: &[(&str, &str)],
    width: usize,
    palette: &Palette,
    key_gap: usize,
) -> Vec<Line<'static>> {
    let (columns, key_width, description_width) = shortcut_columns(keys, width);
    // The transcript grid uses two spaces after a key; the composer uses one.
    let key_width = key_width - 1 + key_gap;
    let description_width = description_width + 1 - key_gap;
    let rows = keys.len().div_ceil(columns);
    let key_style = Style::default().fg(palette.accent.to_color());
    let dim = Style::default().fg(palette.dim.to_color());
    (0..rows)
        .map(|row| {
            let mut spans = Vec::new();
            for column in 0..columns {
                if let Some((key, description)) = keys.get(column * rows + row) {
                    spans.push(Span::styled(format!("  {}", pad(key, key_width)), key_style));
                    spans.push(Span::styled(pad(description, description_width), dim));
                }
            }
            Line::from(spans)
        })
        .collect()
}

fn help_page_layout(width: usize, height: usize, busy: bool) -> (usize, usize, usize) {
    let (columns, _, _) = shortcut_columns(SHORTCUTS, width);
    let rows = SHORTCUTS.len().div_ceil(columns);
    let available = height.saturating_sub(5 + if busy { 2 } else { 0 }).max(2);
    let capacity = if rows > available { available - 1 } else { available };
    let pages = rows.div_ceil(capacity).max(1);
    (capacity, rows.min(available), pages)
}

/// Number of shortcut pages at a terminal size, for clamping navigation.
pub fn help_pages(width: usize, height: usize, busy: bool) -> usize {
    help_page_layout(width, height, busy).2
}

fn shell_bangs(text: &str) -> usize {
    text.bytes().take(2).take_while(|&byte| byte == b'!').count()
}

#[cfg(test)]
mod tests {
    #[test]
    fn picker_history_keys_move_and_modal_deletes_graphemes() {
        use super::{Key, Row, SelectModal, TextModal};
        let mut picker = SelectModal::new("pick", vec![Row::new("one", ""), Row::new("two", "")]);
        picker.key(Key::CtrlN);
        assert_eq!(picker.at, 1);
        picker.key(Key::CtrlP);
        assert_eq!(picker.at, 0);
        let mut modal = TextModal::new("text").default_value("x👩‍💻e\u{301}");
        modal.key(Key::Backspace);
        assert_eq!(modal.text, "x👩‍💻");
        modal.key(Key::Backspace);
        assert_eq!(modal.text, "x");
    }

    #[test]
    fn vertical_motion_follows_wrapped_wide_rows() {
        let mut input = super::InputArea::from_text("ab界cd");
        input.wrap_width.set(4);
        assert!(input.up());
        assert_eq!(input.cursor(), 2);
        assert!(input.down());
        assert_eq!(input.cursor(), 5);
    }

    #[test]
    fn inline_shortcuts_and_narrow_screen_render_without_losing_input() {
        use super::*;
        use ratatui::{backend::TestBackend, Terminal};
        let palette = theme();
        for (width, height) in [(8, 4), (20, 8), (40, 12), (80, 24)] {
            let mut log = ScreenLog::new();
            let input = InputArea::from_text("界👩‍💻 hello");
            let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut screen = InputScreen {
                palette: &palette,
                log: &mut log,
                input: &input,
                searching: false,
                activity: vec![],
                busy: false,
                slam: None,
                bar_origin: (0, 0),
                bar_kind: MeterKind::Line,
                model: "model".into(),
                level: None,
                hint: vec![],
                menu: vec![],
                menu_at: 0,
                help: true,
                help_page: usize::MAX,
                status_line: None,
            };
            term.draw(|frame| {
                screen.draw(frame);
            })
            .unwrap();
            assert_eq!(input.text(), "界👩‍💻 hello");
            assert!(help_pages(width as usize, height as usize, false) >= 1);
            let rendered = screen_text(&term).join("\n");
            assert!(!rendered.contains('┌'), "{width}x{height}: {rendered}");
        }
    }

    #[test]
    fn unicode_editing_and_undo_keep_graphemes_intact() {
        let mut input = super::InputArea::from_text("a👩‍💻e\u{301}");
        input.key(super::Key::Left, false, false);
        input.key(super::Key::Backspace, false, false);
        assert_eq!(input.text(), "ae\u{301}");
        input.key(super::Key::CtrlZ, false, false);
        assert_eq!(input.text(), "a👩‍💻e\u{301}");
        input.key(super::Key::Delete, false, false);
        assert_eq!(input.text(), "a👩‍💻");
    }

    #[test]
    fn control_d_only_quits_on_empty_and_history_aliases_work() {
        use super::{InputArea, InputOutcome, Key};
        let mut input = InputArea::from_text("x");
        assert_eq!(input.key(Key::CtrlD, false, false), InputOutcome::Handled);
        assert_eq!(input.key(Key::CtrlP, false, false), InputOutcome::HistoryPrev);
        assert_eq!(input.key(Key::CtrlN, false, false), InputOutcome::HistoryNext);
        input.set_text("");
        assert_eq!(input.key(Key::CtrlD, false, false), InputOutcome::Quit);
    }

    #[test]
    fn unicode_before_attachment_deletes_the_whole_token() {
        let mut input = super::InputArea::from_text("界[Image #1]");
        input.backspace();
        assert_eq!(input.text(), "界");
    }

    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn theme() -> Palette {
        Palette::dark()
    }

    // ---- the log ------------------------------------------------------------------------------------------ #
    fn set_lines(log: &mut ScreenLog, width: usize, lines: &[&str], marks: Vec<usize>) {
        let rendered: Vec<Line<'static>> = lines.iter().map(|l| Line::raw((*l).to_string())).collect();
        log.set_rendered(width, 0, rendered, marks);
    }

    #[test]
    fn the_view_shows_the_newest_lines_and_scrolling_moves_back() {
        let mut log = ScreenLog::new();
        let lines: Vec<String> = (0..30).map(|i| format!("line {i}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        set_lines(&mut log, 20, &refs, vec![]);
        let view = log.view(5);
        assert_eq!(view.len(), 5);
        assert_eq!(view[4], "line 29");
        assert_eq!(log.top(), 25);
        log.scroll_back(3);
        assert_eq!(log.offset(), 3);
        let view = log.view(5);
        assert_eq!(view[3], "line 25");
        assert_eq!(view[4], "  ↓ 3 newer lines · scroll down, PgDn or End");
        assert!(view[4].contains("3 newer lines"), "{:?}", view[4]);
        log.bottom();
        assert_eq!(log.offset(), 0);
        assert_eq!(log.view(5)[4], "line 29");
        // it cannot scroll past the newest or before the oldest
        log.scroll_back(1000);
        assert_eq!(log.offset(), log.count() - 5);
        log.scroll_forward(1000);
        assert_eq!(log.offset(), 0);
    }

    #[test]
    fn while_scrolled_back_a_print_keeps_the_view_where_it_is() {
        let mut log = ScreenLog::new();
        let lines: Vec<String> = (0..10).map(|i| format!("line {i}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        set_lines(&mut log, 20, &refs, vec![]);
        log.view(5);
        log.scroll_back(2);
        let before: Vec<String> = log.view(5);
        log.set_rendered(20, 10, vec![Line::raw("line 10")], vec![]);
        let after: Vec<String> = log.view(5);
        // the same lines stay in view: the offset grew by the line added below
        assert_eq!(after[..4], before[..4], "{before:?} then {after:?}");
        assert_eq!(log.offset(), 3);
    }

    #[test]
    fn search_marks_every_match_and_moves_between_them() {
        let mut log = ScreenLog::new();
        set_lines(&mut log, 40, &["alpha one", "beta two", "alpha three", "gamma"], vec![]);
        log.view(10);
        // from the newest output at first, the nearest above it: the second alpha
        assert_eq!(log.search("alpha", 0), (2, 2));
        assert_eq!(log.found(), Some((2, 0)));
        assert_eq!(log.search("alpha", 0), (2, 2), "the same one while it still matches");
        assert_eq!(log.search("alpha", -1), (1, 2), "up from the second to the first");
        assert_eq!(log.search("alpha", -1), (2, 2), "and round from the first");
        assert_eq!(
            log.search("alpha", 1),
            (1, 2),
            "down from the second goes round to the first"
        );
        assert_eq!(log.search("nope", 0), (0, 0));
        assert_eq!(log.found(), None);
        assert_eq!(log.query(), "nope");
        log.end_search();
        assert_eq!(log.query(), "");
    }

    #[test]
    fn screen_log_search_stays_visible_in_short_viewport() {
        let mut log = ScreenLog::new();
        let lines: Vec<String> = (0..40)
            .map(|i| {
                if i == 15 {
                    "needle here".to_string()
                } else {
                    format!("line {i}")
                }
            })
            .collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        set_lines(&mut log, 40, &refs, vec![]);
        let _ = log.view(10);
        assert_eq!(log.search("needle", 0), (1, 1));
        assert_eq!(log.found(), Some((15, 0)));
        let shown = log.view(10);
        // Must not be hidden on the bottom "↓ N newer lines" banner row.
        assert!(
            shown[..9].iter().any(|l| l.contains("needle here")),
            "match hidden behind newer-lines banner: {shown:?}"
        );
    }

    #[test]
    fn a_search_finds_every_match_in_a_line() {
        let mut log = ScreenLog::new();
        set_lines(&mut log, 40, &["aa aa"], vec![]);
        let (which, count) = log.search("aa", 0);
        assert_eq!(count, 2);
        assert_eq!(which, 2, "from the newest end: the second match");
        assert_eq!(log.matches(0), vec![(0, 2), (3, 5)]);
        assert_eq!(log.matches(5), Vec::new());
    }

    #[test]
    fn your_messages_are_marks_to_jump_between() {
        let mut log = ScreenLog::new();
        let lines: Vec<String> = (0..20).map(|i| format!("line {i}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        set_lines(&mut log, 40, &refs, vec![2, 10, 15]);
        assert_eq!(log.marks(), [2, 10, 15]);
        log.view(5);
        assert_eq!(log.top(), 15);
        // from the top of the pane: the mark before it, then the one after
        assert!(log.to_mark(-1));
        assert_eq!(log.top(), 10);
        assert!(log.to_mark(1));
        assert_eq!(log.top(), 15);
        assert!(!log.to_mark(1), "nothing after the last mark, and nothing scrolled");
        assert!(log.to_mark(-1));
        assert_eq!(log.top(), 10);
        assert!(log.to_mark(-1));
        assert_eq!(log.top(), 2);
        assert!(!log.to_mark(-1), "nothing earlier");
        let mut fresh = ScreenLog::new();
        set_lines(&mut fresh, 40, &["only"], vec![]);
        assert!(!fresh.to_mark(-1));
    }

    #[test]
    fn jumping_forward_past_the_last_mark_goes_to_the_newest() {
        let mut log = ScreenLog::new();
        let lines: Vec<String> = (0..20).map(|i| format!("line {i}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        set_lines(&mut log, 40, &refs, vec![1]);
        log.view(5);
        log.scroll_back(5);
        assert!(log.offset() > 0);
        assert!(log.to_mark(1));
        assert_eq!(log.offset(), 0);
    }

    #[test]
    fn a_selection_copies_the_text_as_it_was_written() {
        let mut log = ScreenLog::new();
        set_lines(&mut log, 10, &["hello", "world", "second", "line"], vec![]);
        log.view(10);
        log.press(0, 0, Instant::now());
        log.drag(0, 4);
        assert_eq!(log.selected(), "hello");
        log.release();
        log.press(1, 0, Instant::now());
        log.drag(2, 5);
        assert_eq!(log.selected(), "world\nsecond");
        let taken = log.release();
        assert_eq!(taken, Some("world\nsecond".to_string()));
    }

    #[test]
    fn a_wrapped_line_is_copied_joined() {
        let mut log = ScreenLog::new();
        let first = format!("one{WRAP_SPACE}");
        set_lines(&mut log, 6, &[&first, "two"], vec![]);
        log.view(10);
        log.press(0, 0, Instant::now());
        log.drag(1, 5);
        let copied = log.selected();
        assert_eq!(copied, "one two", "the space the wrap stood for is put back");
    }

    #[test]
    fn a_press_and_release_on_one_cell_selects_nothing() {
        let mut log = ScreenLog::new();
        set_lines(&mut log, 20, &["text"], vec![]);
        log.view(5);
        log.press(0, 1, Instant::now());
        assert_eq!(log.selected(), "");
        assert_eq!(log.release(), None);
    }

    #[test]
    fn the_copy_marks_are_not_shown_and_dedent_strips_common_indent() {
        assert_eq!(visible(&format!("a{WRAP_SPACE}b")), "ab");
        assert_eq!(dedent("  a\n    b\n"), "a\n  b\n");
        assert_eq!(dedent("a\n  b"), "a\n  b");
    }

    #[test]
    fn history_caps_entries_at_limit() {
        let mut history = History::new();
        for i in 0..1_200 {
            history.push(&format!("entry {i}"));
        }
        assert_eq!(history.strings().len(), 1_000);
        assert_eq!(history.strings().first().map(String::as_str), Some("entry 200"));
        assert_eq!(history.strings().last().map(String::as_str), Some("entry 1199"));
    }

    // ---- history ------------------------------------------------------------------------------------------ #
    #[test]
    fn history_steps_back_and_forward() {
        let mut history = History::new();
        history.push("one");
        history.push("two");
        history.push("two");
        assert_eq!(history.strings(), ["one", "two"]);
        assert_eq!(history.previous(), Some("two".to_string()));
        assert_eq!(history.previous(), Some("one".to_string()));
        assert_eq!(history.previous(), Some("one".to_string()), "stays at the oldest");
        assert_eq!(history.next(), Some("two".to_string()));
        assert_eq!(history.next(), None, "past the newest, back to what was typed");
        assert_eq!(history.next(), None);
        history.push("");
        assert_eq!(history.strings(), ["one", "two"], "nothing empty is kept");
    }

    #[test]
    fn history_searches_what_was_sent_newest_first() {
        let mut history = History::new();
        for text in ["git status", "cargo test", "git diff"] {
            history.push(text);
        }
        assert_eq!(history.search("git"), ["git diff", "git status"]);
        assert_eq!(history.search("cargo"), ["cargo test"]);
        assert_eq!(history.search("nothing"), Vec::<String>::new());
        assert_eq!(history.search("GIT").len(), 2, "without case");
    }

    // ---- the input ---------------------------------------------------------------------------------------- #
    #[test]
    fn typing_moves_the_cursor_and_edits_around_it() {
        let mut input = InputArea::new();
        for ch in "hello".chars() {
            input.key(Key::Char(ch), false, false);
        }
        assert_eq!(input.text(), "hello");
        assert_eq!(input.cursor(), 5);
        input.key(Key::Left, false, false);
        input.key(Key::Left, false, false);
        assert_eq!(input.cursor(), 3);
        input.key(Key::Char('X'), false, false);
        assert_eq!(input.text(), "helXlo");
        input.key(Key::Backspace, false, false);
        assert_eq!(input.text(), "hello");
        input.key(Key::Delete, false, false);
        assert_eq!(input.text(), "helo");
    }

    #[test]
    fn home_end_and_words() {
        // o n e _ t w o _ t h r e e \n f o u r
        let mut input = InputArea::from_text("one two three\nfour");
        assert_eq!(input.cursor(), 18);
        input.key(Key::Home, false, false);
        assert_eq!(input.cursor(), 14, "the start of the line the cursor is on");
        input.key(Key::End, false, false);
        assert_eq!(input.cursor(), 18);
        input.key(Key::Home, false, false);
        input.key(Key::WordLeft, false, false);
        assert_eq!(input.cursor(), 8, "the word before, across the newline");
        input.key(Key::WordLeft, false, false);
        assert_eq!(input.cursor(), 4);
        input.key(Key::WordRight, false, false);
        assert_eq!(input.cursor(), 7, "past the word after");
        input.key(Key::CtrlA, false, false);
        assert_eq!(input.cursor(), 0, "the very start");
        input.key(Key::CtrlE, false, false);
        assert_eq!(input.cursor(), 13, "the end of the first line");
    }

    #[test]
    fn up_and_down_stay_in_their_column() {
        // a b c \n d e f g h \n i j
        let mut input = InputArea::from_text("abc\ndefgh\nij");
        assert_eq!(input.cursor(), 12);
        assert!(input.up());
        assert_eq!(input.cursor(), 6, "column 2 on 'defgh'");
        input.key(Key::End, false, false);
        assert_eq!(input.cursor(), 9);
        assert!(input.up());
        assert_eq!(input.cursor(), 3, "column 5 on 'abc' is clamped to its end");
        assert!(!input.up(), "no line above the first");
        assert!(input.down());
        assert_eq!(input.cursor(), 7, "column 3 on 'defgh'");
        input.key(Key::End, false, false);
        assert_eq!(input.cursor(), 9);
        assert!(input.down());
        assert_eq!(input.cursor(), 12, "column 5 on 'ij' is clamped to its end");
        assert!(!input.down(), "none below the last");
    }

    #[test]
    fn kill_and_yank_round_trip_through_the_ring() {
        let mut input = InputArea::from_text("one two three");
        input.key(Key::CtrlW, false, false);
        assert_eq!(input.text(), "one two ");
        input.key(Key::CtrlW, false, false);
        assert_eq!(input.text(), "one ");
        assert_eq!(input.kill_ring(), ["two ", "three"]);
        input.key(Key::CtrlY, false, false);
        assert_eq!(input.text(), "one two ");
        assert_eq!(input.cursor(), 8);
        input.key(Key::CtrlK, false, false);
        assert_eq!(input.text(), "one two ");
        input.key(Key::End, false, false);
        input.key(Key::CtrlU, false, false);
        assert_eq!(input.text(), "");
        // the ring keeps what each kill took: the two words, the yanked one killed again, and the line
        assert!(input.kill_ring().len() >= 3, "{:?}", input.kill_ring());
    }

    #[test]
    fn ctrl_k_at_the_end_takes_the_newline() {
        // a b \n c d
        let mut input = InputArea::from_text("ab\ncd");
        input.key(Key::Home, false, false);
        assert_eq!(input.cursor(), 3, "the start of the line the cursor is on");
        input.key(Key::CtrlK, false, false);
        assert_eq!(input.text(), "ab\n", "the line to its end");
        input.key(Key::CtrlK, false, false);
        assert_eq!(input.text(), "ab\n", "at the end of the text, nothing");
        input.key(Key::Up, false, false);
        input.key(Key::End, false, false);
        assert_eq!(input.cursor(), 2);
        input.key(Key::CtrlK, false, false);
        assert_eq!(
            input.text(),
            "ab",
            "at the end of a line, the newline itself joins them"
        );
    }

    #[test]
    fn a_selection_is_cut_or_replaced() {
        let mut input = InputArea::from_text("hello");
        input.key(Key::Home, false, false);
        input.key(Key::ShiftRight, false, false);
        input.key(Key::ShiftRight, false, false);
        assert_eq!(input.selection(), Some((0, 2)));
        input.key(Key::Char('X'), false, false);
        assert_eq!(input.text(), "Xllo");
        assert_eq!(input.selection(), None);
    }

    #[test]
    fn enter_submits_and_the_new_line_keys_insert_one() {
        let mut input = InputArea::from_text("hi");
        assert_eq!(input.key(Key::Enter, false, false), InputOutcome::Submit("hi".into()));
        assert_eq!(input.key(Key::NewLine, false, false), InputOutcome::NewLine);
        assert_eq!(input.text(), "hi\n");
        assert_eq!(input.key(Key::Tab, false, false), InputOutcome::Handled);
        assert_eq!(input.text(), "hi\n    ");
    }

    #[test]
    fn up_on_an_empty_input_takes_a_queued_message_back() {
        let mut busy = InputArea::new();
        assert_eq!(busy.key(Key::Up, true, true), InputOutcome::TakeBack);
        assert_eq!(busy.key(Key::Up, true, false), InputOutcome::HistoryPrev);
        assert_eq!(busy.key(Key::Up, false, true), InputOutcome::HistoryPrev);
        let mut filled = InputArea::from_text("typing");
        assert_eq!(filled.key(Key::Up, true, true), InputOutcome::HistoryPrev);
    }

    #[test]
    fn the_shortcuts_of_the_input_area() {
        let mut input = InputArea::new();
        assert_eq!(input.key(Key::CtrlR, false, false), InputOutcome::HistorySearch);
        assert_eq!(input.key(Key::AltP, false, false), InputOutcome::ModelPicker);
        assert_eq!(input.key(Key::Escape, false, false), InputOutcome::Escape);
        assert_eq!(input.key(Key::CtrlC, false, false), InputOutcome::Escape);
        assert_eq!(input.key(Key::CtrlD, false, false), InputOutcome::Quit);
        input.key(Key::Char('a'), false, false);
        input.key(Key::Home, false, false);
        assert_eq!(
            input.key(Key::CtrlD, false, false),
            InputOutcome::Handled,
            "with text, Ctrl-D deletes"
        );
        assert!(input.is_empty());
        assert_eq!(input.key(Key::CtrlL, false, false), InputOutcome::Ignored);
        assert_eq!(input.key(Key::AltUp, false, false), InputOutcome::Ignored);
        assert_eq!(input.search_query(), "");
        input.set_search_query("git");
        assert_eq!(input.search_query(), "git");
    }

    #[test]
    fn rows_and_columns_count_wide_characters() {
        let input = InputArea::from_text("你\nab");
        assert_eq!(input.row_col(), (1, 2));
        assert_eq!(input.lines(), ["你", "ab"]);
    }

    // ---- pickers ------------------------------------------------------------------------------------------ #
    fn rows(labels: &[&str]) -> Vec<Row> {
        labels.iter().map(|l| Row::new(*l, "")).collect()
    }

    #[test]
    fn a_picker_moves_and_picks() {
        let mut picker = SelectModal::new("Pick", rows(&["a", "b", "c"]));
        assert_eq!(picker.at, 0);
        picker.key(Key::Down);
        picker.key(Key::Down);
        picker.key(Key::Down);
        assert_eq!(picker.at, 2, "clamped at the end");
        picker.key(Key::Up);
        assert_eq!(picker.key(Key::Enter), Some(Choice::Row(1)));
    }

    fn grouped() -> SelectModal {
        SelectModal::new(
            "Model",
            vec![
                Row::heading("ChatGPT", "your plan"),
                Row::new("gpt-a", "current"),
                Row::new("gpt-b", ""),
                Row::heading("Verloc", "10.0.0.1"),
                Row::new("savant", ""),
                Row::heading("", ""),
                Row::new("+ Connect", ""),
            ],
        )
    }

    #[test]
    fn headings_are_shown_and_never_picked() {
        let mut modal = grouped();
        assert_eq!(modal.at, 1, "starts on the first row, not on its heading");
        assert_eq!(grouped().initial(3).at, 4);
        modal.key(Key::Up);
        assert_eq!(modal.at, 1);
        modal.key(Key::Down);
        modal.key(Key::Down);
        assert_eq!(modal.at, 4, "over the heading");
        assert_eq!(modal.key(Key::Enter), Some(Choice::Row(4)));
        // A match keeps its heading, and a heading its whole group.
        let mut modal = grouped();
        for ch in "sav".chars() {
            assert_eq!(modal.key(Key::Char(ch)), None);
        }
        assert_eq!(modal.shown(), [3, 4]);
        assert_eq!(modal.key(Key::Enter), Some(Choice::Row(4)));
        let mut modal = grouped();
        for ch in "chatg".chars() {
            assert_eq!(modal.key(Key::Char(ch)), None);
        }
        assert_eq!(modal.shown(), [0, 1, 2]);
    }

    #[test]
    fn rows_that_arrive_late_do_not_move_the_choice() {
        let mut modal = grouped().initial(4).typed("Use {}", "");
        let mut rows = modal.rows.clone();
        rows.insert(2, Row::new("gpt-new", ""));
        modal.replace_rows(rows.clone(), Some(5));
        assert_eq!(modal.rows[modal.at].label, "savant");
        // What is being typed stays chosen, and a row that is gone gives way to one that is there.
        for ch in "savant-9".chars() {
            assert_eq!(modal.key(Key::Char(ch)), None);
        }
        assert_eq!(modal.at, modal.extra());
        rows.push(Row::new("other", ""));
        modal.replace_rows(rows, None);
        assert_eq!(modal.key(Key::Enter), Some(Choice::Typed("savant-9".into())));
        let mut modal = grouped().initial(4);
        modal.replace_rows(vec![Row::heading("ChatGPT", ""), Row::new("gpt-a", "")], None);
        assert_eq!(modal.at, 1);
    }

    #[test]
    fn a_grouped_list_names_each_group_and_the_one_it_starts_in() {
        let p = Palette::dark();
        let text = |modal: &SelectModal, height| -> Vec<String> {
            select_lines(modal, 60, height, &p)
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                        .trim_end()
                        .to_string()
                })
                .collect()
        };
        assert_eq!(
            text(&grouped(), 30)[..10],
            [
                " Model",
                "",
                " ChatGPT · your plan",
                " ❯ gpt-a      current",
                "   gpt-b",
                "",
                " Verloc · 10.0.0.1",
                "   savant",
                "",
                "   + Connect"
            ]
        );
        let mut rows = vec![Row::heading("ChatGPT", "")];
        rows.extend((0..40).map(|i| Row::new(format!("gpt-{i}"), "")));
        let scrolled = text(&SelectModal::new("Model", rows).initial(30), 24);
        assert_eq!(scrolled[2], " ChatGPT", "{scrolled:?}");
        assert!(scrolled.iter().any(|line| line.trim() == "30 of 40"), "{scrolled:?}");
        assert!(scrolled.len() <= 24);
    }

    #[test]
    fn a_picker_filters_as_you_type() {
        let mut picker = SelectModal::new("Pick", rows(&["alpha", "beta", "alphabet"]));
        for ch in "alp".chars() {
            picker.key(Key::Char(ch));
        }
        assert_eq!(picker.filter, "alp");
        assert_eq!(picker.shown(), [0, 2]);
        assert_eq!(picker.visible().len(), 2);
        assert_eq!(picker.key(Key::Enter), Some(Choice::Row(0)));
        picker.key(Key::Backspace);
        assert_eq!(picker.filter, "al");
        // a filter that matches nothing leaves nothing
        for ch in "zzz".chars() {
            picker.key(Key::Char(ch));
        }
        assert!(picker.shown().is_empty());
        assert_eq!(picker.key(Key::Enter), Some(Choice::Cancelled));
    }

    #[test]
    fn a_picker_offers_what_was_typed_when_no_row_is_it() {
        let mut picker = SelectModal::new("Model", rows(&["gpt-5", "claude"])).typed("Use “{}”", "not listed");
        for ch in "custom".chars() {
            picker.key(Key::Char(ch));
        }
        assert_eq!(picker.shown(), [2]);
        let every = picker.every();
        assert_eq!(every[2].label, "Use “custom”");
        assert_eq!(every[2].detail, "not listed");
        assert_eq!(picker.key(Key::Enter), Some(Choice::Typed("custom".into())));
        // an exact label is not offered twice
        let mut picker = SelectModal::new("Model", rows(&["gpt-5"])).typed("Use “{}”", "");
        for ch in "gpt-5".chars() {
            picker.key(Key::Char(ch));
        }
        assert_eq!(picker.shown(), [0]);
    }

    #[test]
    fn a_pickers_own_keys_end_it_with_their_name() {
        // Unfiltered picker: single-char actions trigger directly.
        let mut picker = SelectModal::new("Session", rows(&["one", "two"]))
            .unfiltered()
            .action('r', "rename")
            .action('d', "delete");
        picker.key(Key::Down);
        assert_eq!(
            picker.key(Key::Char('r')),
            Some(Choice::Action("rename".into(), Some(1)))
        );
        // Filterable picker: typing 'r' filters instead of firing action; Ctrl-R triggers action.
        let mut picker = SelectModal::new("Session", rows(&["one", "two"]))
            .action('r', "rename")
            .action('d', "delete");
        assert_eq!(picker.key(Key::Char('r')), None);
        assert_eq!(picker.filter, "r");
        picker.key(Key::Backspace);
        picker.key(Key::Down);
        assert_eq!(picker.key(Key::CtrlR), Some(Choice::Action("rename".into(), Some(1))));
    }

    #[test]
    fn dedent_handles_multibyte_whitespace_and_input_yank_backtab_stay_safe() {
        // NBSP (\u{00a0}) is 2 bytes in UTF-8; dedent must slice on UTF-8 byte boundary.
        let out = dedent("\u{00a0} a\n\u{00a0} b");
        assert_eq!(out, "a\nb");

        // Yank over an active selection followed by yank_pop must not underflow/panic.
        let mut area = InputArea::new();
        area.set_text("alpha beta");
        area.kill_word(); // kills "beta"
        area.set_text("gamma delta");
        area.kill_word(); // kills "delta"
        area.set_text("hello world");
        // Select "world" (anchor < cursor)
        for _ in 0..5 {
            area.key(Key::ShiftLeft, false, false);
        }
        area.key(Key::CtrlY, false, false);
        assert_eq!(area.text(), "hello delta");
        area.key(Key::YankPop, false, false);
        assert_eq!(area.text(), "hello beta");

        // BackTab clears selection and yank_start.
        area.set_text("    indented");
        area.key(Key::ShiftLeft, false, false);
        assert!(area.selection().is_some());
        area.key(Key::BackTab, false, false);
        assert_eq!(area.text(), "indented");
        assert!(area.selection().is_none());
    }

    #[test]
    fn screen_log_reflow_preserves_set_rendered_lines() {
        let mut log = ScreenLog::new();
        log.set_rendered(40, 0, vec![Line::raw("rendered line")], vec![]);
        assert_eq!(log.lines(), ["rendered line"]);
        log.reflow(80);
        assert_eq!(log.lines(), ["rendered line"]);
    }

    #[test]
    fn escape_cancels() {
        let mut picker = SelectModal::new("Pick", rows(&["a"]));
        assert_eq!(picker.key(Key::Escape), Some(Choice::Cancelled));
        let mut picker = SelectModal::new("Pick", rows(&["a"]));
        assert_eq!(picker.key(Key::CtrlC), Some(Choice::Cancelled));
        let mut picker = SelectModal::new("Pick", rows(&["a"]));
        assert_eq!(picker.key(Key::CtrlD), Some(Choice::Cancelled));
    }

    #[test]
    fn a_picker_can_be_the_rows_in_their_place() {
        let picker = SelectModal::new("Pick", rows(&["a", "b"])).initial(1);
        assert_eq!(picker.at, 1);
        let picker = SelectModal::new("Pick", rows(&["a", "b"])).initial(9);
        assert_eq!(picker.at, 1, "clamped");
    }

    #[test]
    fn a_text_modal_returns_what_was_typed() {
        let mut modal = TextModal::new("Name it");
        for ch in "hello".chars() {
            modal.key(Key::Char(ch));
        }
        assert_eq!(modal.text, "hello");
        modal.key(Key::Backspace);
        assert_eq!(modal.text, "hell");
        assert_eq!(modal.key(Key::Enter), Some(Some("hell".into())));
        let mut empty = TextModal::new("Name it");
        assert_eq!(empty.key(Key::Enter), Some(None));
        assert_eq!(empty.key(Key::Escape), Some(None));
        // a default is there to send back
        let mut with = TextModal::new("Rename").default_value("session one");
        assert_eq!(with.text, "session one");
        assert_eq!(with.at, 11);
        with.key(Key::Char('!'));
        assert_eq!(with.text, "session one!");
        // only what is asked is taken: a rename is trimmed
        let mut spaces = TextModal::new("Rename").default_value(" x ");
        assert_eq!(spaces.key(Key::Enter), Some(Some("x".into())));
    }

    #[test]
    fn a_secret_is_shown_as_dots_and_its_spaces_dropped() {
        let mut modal = TextModal::new("API key").hidden();
        for ch in "sk ab c".chars() {
            modal.key(Key::Char(ch));
        }
        assert_eq!(modal.text, "skabc");
        assert_eq!(modal.shown(), "•••••");
        assert_eq!(modal.key(Key::Enter), Some(Some("skabc".into())));
        let visible = TextModal::new("Name").default_value("abc");
        assert_eq!(visible.shown(), "abc");
    }

    #[test]
    fn a_pasted_key_is_joined_into_one_line() {
        let mut modal = TextModal::new("API key").hidden();
        modal.key(Key::Paste("sk-abc\n def \n".into()));
        assert_eq!(modal.text, "sk-abcdef");
        let mut visible = TextModal::new("Name");
        visible.key(Key::Paste("a\nb".into()));
        assert_eq!(visible.text, "a b");
    }

    // ---- drawing ------------------------------------------------------------------------------------------ #
    fn draw(log: &mut ScreenLog, input: &InputArea, palette: &Palette) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let screen = InputScreen {
            palette,
            log,
            input,
            searching: false,
            activity: vec![Span::raw("Working")],
            busy: false,
            slam: None,
            bar_origin: (60, 12),
            bar_kind: MeterKind::Line,
            model: "gpt-5 · high".into(),
            level: Some(0.25),
            hint: vec![Span::styled("? for shortcuts", Style::default())],
            menu: Vec::new(),
            menu_at: 0,
            help: false,
            help_page: 0,
            status_line: None,
        };
        terminal
            .draw(|f| {
                let mut screen = screen;
                screen.draw(f);
            })
            .unwrap();
        terminal
    }

    fn screen_text(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        let area = *buffer.area();
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn the_screen_shows_the_log_above_the_input_and_the_footer() {
        let palette = theme();
        let mut log = ScreenLog::new();
        set_lines(&mut log, 80, &["the model said this", "and this"], vec![]);
        let input = InputArea::from_text("half a message");
        let terminal = draw(&mut log, &input, &palette);
        let text = screen_text(&terminal);
        assert!(text[0].contains("the model said this"), "{:?}", text[0]);
        assert!(text[1].contains("and this"), "{:?}", text[1]);
        let joined = text.join("\n");
        assert!(joined.contains("› half a message"), "{joined}");
        assert!(joined.contains("gpt-5 · high"), "{joined}");
        assert!(joined.contains("CTX 25%"), "{joined}");
        assert!(joined.contains("? for shortcuts"), "{joined}");
        assert!(joined.contains(" 25%"), "{joined}");
        assert_eq!(text.iter().filter(|line| *line == &"─".repeat(80)).count(), 2);
        assert!(text.iter().any(|line| line.starts_with("› half a message")));
    }

    #[test]
    fn an_empty_input_shows_what_can_be_typed() {
        let palette = theme();
        let mut log = ScreenLog::new();
        log.reflow(80);
        let terminal = draw(&mut log, &InputArea::new(), &palette);
        let joined = screen_text(&terminal).join("\n");
        assert!(joined.contains("Ask anything · / commands · @ files"), "{joined}");
        assert!(joined.contains("› "), "{joined}");
    }

    #[test]
    fn a_working_model_says_so_and_the_input_placeholder_changes() {
        let palette = theme();
        let mut log = ScreenLog::new();
        log.reflow(80);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|f| {
                let input = InputArea::new();
                let mut screen = InputScreen {
                    palette: &palette,
                    log: &mut log,
                    input: &input,
                    searching: false,
                    activity: vec![Span::raw("Running")],
                    busy: true,
                    slam: None,
                    bar_origin: (60, 12),
                    bar_kind: MeterKind::Line,
                    model: "m".into(),
                    level: None,
                    hint: vec![Span::raw("enter queues a message")],
                    menu: Vec::new(),
                    menu_at: 0,
                    help: false,
                    help_page: 0,
                    status_line: None,
                };
                screen.draw(f);
            })
            .unwrap();
        let joined = screen_text(&terminal).join("\n");
        assert!(joined.contains("Running"), "{joined}");
        assert!(
            joined.contains("Write to the model; it reads this before its next step"),
            "{joined}"
        );
        assert!(joined.contains("enter queues a message"), "{joined}");
    }

    #[test]
    fn a_shell_command_is_prompted_as_a_bang() {
        let palette = theme();
        let mut log = ScreenLog::new();
        log.reflow(80);
        let terminal = draw(&mut log, &InputArea::from_text("ls -la"), &palette);
        let joined = screen_text(&terminal).join("\n");
        // The typed bang is itself the prompt, with a display-only separator.
        let mut log = ScreenLog::new();
        log.reflow(80);
        let terminal2 = draw(&mut log, &InputArea::from_text("!ls -la"), &palette);
        let joined2 = screen_text(&terminal2).join("\n");
        assert!(joined2.contains("! ls -la"), "{joined2}");
        assert!(!joined2.contains("› !"), "{joined2}");
        assert!(joined.contains("› ls -la"), "{joined}");
    }

    #[test]
    fn the_menu_lists_the_suggestions_with_the_chosen_one_marked() {
        let palette = theme();
        let mut log = ScreenLog::new();
        log.reflow(80);
        let menu = vec![
            Row::new("/help", "commands and keys"),
            Row::new("/model", "switch the model"),
            Row::new("/quit", "leave"),
        ];
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|f| {
                let input = InputArea::from_text("/");
                let mut screen = InputScreen {
                    palette: &palette,
                    log: &mut log,
                    input: &input,
                    searching: false,
                    activity: Vec::new(),
                    busy: false,
                    slam: None,
                    bar_origin: (60, 12),
                    bar_kind: MeterKind::Line,
                    model: "m".into(),
                    level: None,
                    hint: Vec::new(),
                    menu,
                    menu_at: 1,
                    help: false,
                    help_page: 0,
                    status_line: None,
                };
                screen.draw(f);
            })
            .unwrap();
        let text = screen_text(&terminal);
        let joined = text.join("\n");
        assert!(joined.contains("/help"), "{joined}");
        assert!(joined.contains("switch the model"), "{joined}");
        let chosen = text.iter().find(|l| l.contains("❯")).unwrap();
        assert!(chosen.contains("/model"), "{chosen:?}");
        // with the menu up there is no footer
        assert!(!joined.contains("? for shortcuts"));
    }

    #[test]
    fn the_status_line_sits_above_the_footer_and_is_hidden_with_it() {
        let palette = theme();
        let mut log = ScreenLog::new();
        log.reflow(20);
        let input = InputArea::new();
        let status = "\x1b]8;;https://example.com\x07link\x1b]8;;\x07\x07 \x1b[1;34m中文测试row\x1b[0m extra";
        let mut terminal = Terminal::new(TestBackend::new(20, 12)).unwrap();
        let mut screen = InputScreen {
            palette: &palette,
            log: &mut log,
            input: &input,
            searching: false,
            activity: vec![],
            busy: false,
            slam: None,
            bar_origin: (0, 12),
            bar_kind: MeterKind::Line,
            model: "m".into(),
            level: None,
            hint: vec![],
            menu: vec![],
            menu_at: 0,
            help: false,
            help_page: 0,
            status_line: Some(status),
        };
        terminal
            .draw(|f| {
                screen.draw(f);
            })
            .unwrap();
        let text = screen_text(&terminal);
        let rows: Vec<&str> = text.iter().map(|l| l.trim_end()).collect();
        let row = rows.len() - 2;
        assert!(rows[row].contains("link"), "status row above the footer: {rows:?}");
        assert!(row + 1 < rows.len(), "a footer follows the status row");
        assert!(
            rows[row + 1].contains("m"),
            "footer directly below: {:?}",
            rows[row + 1]
        );
        assert!(!rows[row].contains('\x07'), "{:?}", rows[row]);
        assert!(!rows[row].contains("https://"), "{:?}", rows[row]);
        let compact: String = rows[row].chars().filter(|c| !c.is_whitespace()).collect();
        assert!(compact.starts_with("link中文测试row"), "{:?}", rows[row]);
        assert!(!rows[row].contains("extra"), "clipped at the width: {:?}", rows[row]);
        // ANSI bold blue is kept on the coloured cell.
        let buffer = terminal.backend().buffer();
        let area = *buffer.area();
        let cell = (0..area.width)
            .map(|x| &buffer[(x, row as u16)])
            .find(|c| c.symbol() == "中")
            .expect("the coloured cell");
        assert_eq!(cell.fg, ratatui::style::Color::Blue);
        assert!(cell.modifier.contains(ratatui::style::Modifier::BOLD));
        // The status row takes its place from the log, not from the input or the footer.
        let log_rows = (0..area.height).filter(|y| text[*y as usize].contains("─")).count();
        assert_eq!(log_rows, 2);
        // With the menu open both the status row and the footer are gone.
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        screen.menu = vec![Row::new("/help", "commands and keys")];
        terminal
            .draw(|f| {
                screen.draw(f);
            })
            .unwrap();
        let joined = screen_text(&terminal).join("\n");
        assert!(!joined.contains("link"), "{joined}");
        assert!(!joined.contains("? for shortcuts"), "{joined}");
        // Help hides it too.
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
        screen.menu.clear();
        screen.help = true;
        terminal
            .draw(|f| {
                screen.draw(f);
            })
            .unwrap();
        let joined = screen_text(&terminal).join("\n");
        assert!(!joined.contains("link"), "{joined}");
    }

    #[test]
    fn status_line_spans_keep_colours_and_clip_to_the_width() {
        let spans = status_spans("\x1b[1;34m中文\x1b[0m extra", 5);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "中文 ");
        assert_eq!(spans[0].style.fg, Some(ratatui::style::Color::Blue));
        assert!(spans[0].style.add_modifier.contains(ratatui::style::Modifier::BOLD));
        // Carriage returns keep the last segment; tabs stop at 4 columns; other control bytes go.
        let spans = status_spans("one\rtwo\x07\tthree", 20);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "two three");
        // What `tput sgr0` ends with leaves nothing behind, and neither does a one-character control sequence.
        let spans = status_spans("\x1b[1mbold\x1b(B\x1b[m plain\u{9b}31m", 20);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "bold plain31m");
        // True colour and 256-colour sequences are understood.
        let spans = status_spans("\x1b[38;5;196mR\x1b[38;2;1;2;3mT", 10);
        assert_eq!(spans[0].style.fg, Some(ratatui::style::Color::Indexed(196)));
        assert_eq!(spans[1].style.fg, Some(ratatui::style::Color::Rgb(1, 2, 3)));
        assert!(status_spans("anything", 0).is_empty());
        // Tabs align to 4 visible columns even after ANSI SGR sequences, and DCS/APC/PM/SOS payloads are stripped.
        let spans = status_spans("\x1b[38;5;196ma\x1b[0m\tb", 20);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "a   b");
        let spans = status_spans("ok\x1bP1+r524742\x1b\\\x1b_apc\x1b\\\x1b^pm\x1b\\\x1bXsos\x1b\\!", 20);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "ok!");
        // ZWJ emoji fits cleanly in 2 cells without splitting mid-cluster.
        let spans = status_spans("👩‍💻x", 2);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "👩‍💻");
    }

    #[test]
    fn the_help_page_lists_the_shortcuts() {
        let palette = theme();
        let mut log = ScreenLog::new();
        log.reflow(100);
        let input = InputArea::new();
        let mut all_pages = String::new();
        for page in 0..help_pages(100, 60, false) {
            let mut terminal = Terminal::new(TestBackend::new(100, 60)).unwrap();
            terminal
                .draw(|f| {
                    let mut screen = InputScreen {
                        palette: &palette,
                        log: &mut log,
                        input: &input,
                        searching: false,
                        activity: Vec::new(),
                        busy: false,
                        slam: None,
                        bar_origin: (60, 12),
                        bar_kind: MeterKind::Line,
                        model: "m".into(),
                        level: None,
                        hint: Vec::new(),
                        menu: Vec::new(),
                        menu_at: 0,
                        help: true,
                        help_page: page,
                        status_line: None,
                    };
                    screen.draw(f);
                })
                .unwrap();
            all_pages.push_str(&screen_text(&terminal).join("\n"));
        }
        for (key, what) in SHORTCUTS {
            assert!(all_pages.contains(what), "{what} missing");
            assert!(all_pages.contains(key), "{key} missing");
        }
        assert!(!all_pages.contains("/status"));
        assert!(!all_pages.contains("? for shortcuts"));
    }

    #[test]
    fn an_explicit_stage_does_not_replace_the_numeric_context_label() {
        let palette = theme();
        let mut log = ScreenLog::new();
        log.reflow(100);
        let slam = Slam::new(0.8, 0.3, "80K → 30K", true);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|f| {
                let input = InputArea::new();
                let mut screen = InputScreen {
                    palette: &palette,
                    log: &mut log,
                    input: &input,
                    searching: false,
                    activity: Vec::new(),
                    busy: true,
                    slam: Some(&slam),
                    bar_origin: (70, 24),
                    bar_kind: MeterKind::Line,
                    model: "m".into(),
                    level: Some(0.8),
                    hint: Vec::new(),
                    menu: Vec::new(),
                    menu_at: 0,
                    help: false,
                    help_page: 0,
                    status_line: None,
                };
                screen.draw(f);
            })
            .unwrap();
        let joined = screen_text(&terminal).join("\n");
        assert!(joined.contains("The model is editing its own context"), "{joined}");
        assert!(joined.contains("CTX 80%"), "{joined}");
    }

    #[test]
    fn a_narrow_footer_gives_things_up_in_order() {
        let palette = theme();
        let mut log = ScreenLog::new();
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        terminal
            .draw(|f| {
                let input = InputArea::new();
                let mut screen = InputScreen {
                    palette: &palette,
                    log: &mut log,
                    input: &input,
                    searching: false,
                    activity: Vec::new(),
                    busy: false,
                    slam: None,
                    bar_origin: (20, 12),
                    bar_kind: MeterKind::Line,
                    model: "a-very-long-model-name · high effort".into(),
                    level: Some(0.5),
                    hint: vec![Span::raw("? for shortcuts")],
                    menu: Vec::new(),
                    menu_at: 0,
                    help: false,
                    help_page: 0,
                    status_line: None,
                };
                screen.draw(f);
            })
            .unwrap();
        let text = screen_text(&terminal);
        let footer = text.last().unwrap();
        assert!(width(footer) <= 40, "{footer:?}");
        // At 40 columns only the model fits.
        assert_eq!(footer.trim(), "a-very-long-model-name · high effort");
        assert!(!footer.contains("? for shortcuts"), "{footer:?}");
        assert!(!footer.contains("50%"), "{footer:?}");
    }

    #[test]
    fn durations_read_as_people_say_them() {
        assert_eq!(duration(3.0), "3s");
        assert_eq!(duration(0.4), "0s");
        assert_eq!(duration(125.0), "2m 05s");
        assert_eq!(duration(3725.0), "1h 02m");
        assert_eq!(duration(-1.0), "0s");
    }

    #[test]
    fn editor_command_places_the_cursor_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        for (name, arg) in [
            ("nano", "+2,6"),
            ("vim", "+normal! G$"),
            ("emacs", "+2:6"),
            ("vi", "+2"),
        ] {
            let exe = dir.path().join(name);
            std::fs::write(&exe, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            std::env::set_var("VISUAL", &exe);
            let argv = editor_command("/tmp/x.md", "first\nabcde");
            assert_eq!(
                argv,
                vec![
                    exe.to_string_lossy().to_string(),
                    arg.to_string(),
                    "/tmp/x.md".to_string()
                ]
            );
        }
        std::env::set_var("VISUAL", "code --wait");
        assert_eq!(editor_command("/tmp/x.md", "a"), vec!["code", "--wait", "/tmp/x.md"]);
        std::env::remove_var("VISUAL");
    }

    #[test]
    fn ago_epoch_uses_a_date_past_thirty_days() {
        let now = 1_700_000_000.0;
        assert_eq!(ago_epoch(now - 10.0, now), "just now");
        assert_eq!(ago_epoch(now - 240.0, now), "4m ago");
        assert_eq!(ago_epoch(now - 3.0 * 3600.0, now), "3h ago");
        assert_eq!(ago_epoch(now - 86400.0 - 60.0, now), "yesterday");
        assert_eq!(ago_epoch(now - 5.0 * 86400.0, now), "5d ago");
        let far = ago_epoch(now - 40.0 * 86400.0, now);
        assert_eq!(far.len(), 10, "YYYY-MM-DD: {far}");
        assert!(far.contains('-'), "{far}");
    }

    #[test]
    fn help_page_is_drawn_with_a_page_counter_when_it_overflows() {
        let palette = theme();
        let mut log = ScreenLog::new();
        log.reflow(60);
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        let input = InputArea::from_text("");
        let mut screen = InputScreen {
            palette: &palette,
            log: &mut log,
            input: &input,
            searching: false,
            activity: vec![],
            busy: false,
            slam: None,
            bar_origin: (0, 12),
            bar_kind: MeterKind::Wide,
            model: "m".into(),
            level: None,
            hint: vec![],
            menu: vec![],
            menu_at: 0,
            help: true,
            help_page: 0,
            status_line: None,
        };
        terminal
            .draw(|f| {
                screen.draw(f);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let area = *buffer.area();
        let text: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol().to_string()).collect())
            .collect();
        let joined = text.join("\n");
        assert!(joined.contains("1/3 · ↑↓ more · esc close"), "{joined}");
    }
}
