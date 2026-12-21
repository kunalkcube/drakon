//! Markdown for the terminal: `pulldown-cmark` in, styled `ratatui` lines out.
//!
//! The same shapes the Python interface draws with rich: headings bold (the first level also italic and underlined)
//! without their `#`s; code blocks unindented and unboxed, in the palette's own few colours; `-` and `1.` for list
//! items; tables in full boxes; a rule is `---`. Text is wrapped to the width with the CJK-aware wrapper, so a run
//! of Chinese or Japanese wraps between its characters.
//!
//! Streaming fits it: a reply arrives a line at a time, so the renderer takes whatever text there is (a fence not
//! closed yet is still a code block) and gives the same lines for the same text every time.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::style::{word_ranges, Palette};

/// `text` as styled terminal lines, at most `width` cells wide.
pub fn render(text: &str, width: usize, p: &Palette) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    Renderer::new(width, p).run(text)
}

type Cells = Vec<(char, Style)>;

/// The renderer proper: one pass over the events, a logical line of styled cells at a time.
struct Renderer<'a> {
    width: usize,
    p: &'a Palette,
    out: Vec<Line<'static>>,
    cur: Cells,
    inline: Vec<Style>,
    prefix: Vec<(String, String, Style, bool)>,
    lists: Vec<ListState>,
    code: Option<String>,
    table: Option<Table>,
    link: Option<String>,
}

struct ListState {
    ordered: bool,
    next: u64,
}

#[derive(Default)]
struct Table {
    rows: Vec<Vec<String>>,
    header_rows: usize,
    cell: String,
}

impl<'a> Renderer<'a> {
    fn new(width: usize, p: &'a Palette) -> Self {
        Self {
            width: width.max(1),
            p,
            out: Vec::new(),
            cur: Vec::new(),
            inline: Vec::new(),
            prefix: Vec::new(),
            lists: Vec::new(),
            code: None,
            table: None,
            link: None,
        }
    }

    fn style(&self) -> Style {
        self.inline.iter().fold(Style::default(), |a, b| a.patch(*b))
    }

    fn run(mut self, text: &str) -> Vec<Line<'static>> {
        let mut options = Options::empty();
        options.insert(Options::ENABLE_TABLES);
        options.insert(Options::ENABLE_TASKLISTS);
        options.insert(Options::ENABLE_STRIKETHROUGH);
        options.insert(Options::ENABLE_FOOTNOTES);
        let parser = Parser::new_ext(text, options);
        // Coalesce adjacent `Event::Text` fragments (which pulldown-cmark splits around entities and `[`/`]`)
        // before running `ui::clean`, so decoded HTML entities like `&#x1b;[31m` are stripped as complete sequences.
        let mut pending_text = String::new();
        for event in parser {
            match event {
                Event::Text(chunk) => pending_text.push_str(&chunk),
                other => {
                    if !pending_text.is_empty() {
                        let merged = std::mem::take(&mut pending_text);
                        self.text(&merged);
                    }
                    self.event(other);
                }
            }
        }
        if !pending_text.is_empty() {
            self.text(&pending_text);
        }
        self.finish();
        self.out
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.text(&text),
            Event::Code(text) => {
                let cleaned = crate::ui::clean(&text);
                if let Some(table) = self.table.as_mut() {
                    table.cell.push_str(&cleaned);
                } else {
                    let style = Style::default().fg(self.p.code.to_color());
                    for ch in cleaned.chars() {
                        self.push(ch, style);
                    }
                }
            }
            Event::Html(text) | Event::InlineHtml(text) => {
                self.text(&text);
            }
            Event::SoftBreak => {
                if let Some(table) = self.table.as_mut() {
                    table.cell.push(' ');
                } else {
                    self.push(' ', self.style());
                }
            }
            Event::HardBreak => {
                if let Some(table) = self.table.as_mut() {
                    table.cell.push(' ');
                } else {
                    self.break_line();
                }
            }
            Event::Rule => {
                self.flush();
                self.block_gap();
                let style = Style::default().fg(self.p.rule.to_color());
                for ch in "---".chars() {
                    self.push(ch, style);
                }
                self.flush();
                self.block_gap();
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "[x] " } else { "[ ] " };
                if let Some(table) = self.table.as_mut() {
                    table.cell.push_str(mark);
                } else {
                    let style = Style::default().fg(if done { self.p.ok } else { self.p.dim }.to_color());
                    for ch in mark.chars() {
                        self.push(ch, style);
                    }
                }
            }
            Event::FootnoteReference(name) => {
                let cleaned = crate::ui::clean(&name);
                let token = format!("[{cleaned}]");
                if let Some(table) = self.table.as_mut() {
                    table.cell.push_str(&token);
                } else {
                    let style = Style::default().fg(self.p.dim.to_color());
                    for ch in token.chars() {
                        self.push(ch, style);
                    }
                }
            }
            Event::InlineMath(text) | Event::DisplayMath(text) => {
                let cleaned = crate::ui::clean(&text);
                if let Some(table) = self.table.as_mut() {
                    table.cell.push_str(&cleaned);
                } else {
                    let style = Style::default().fg(self.p.code.to_color());
                    for ch in cleaned.chars() {
                        self.push(ch, style);
                    }
                }
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { level, .. } => {
                self.flush();
                self.block_gap();
                self.inline.push(heading_style(heading_number(level), self.p));
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.prefix
                    .push(("▌ ".to_string(), "▌ ".to_string(), self.dim_italic(), false));
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                self.block_gap();
                let language = match kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some(language);
            }
            Tag::List(start) => {
                self.flush();
                self.lists.push(ListState {
                    ordered: start.is_some(),
                    next: start.unwrap_or(1),
                });
            }
            Tag::Item => {
                self.flush();
                let marker = match self.lists.last_mut() {
                    Some(list) if list.ordered => {
                        let n = list.next;
                        list.next += 1;
                        format!("{n}. ")
                    }
                    _ => "- ".to_string(),
                };
                let style = Style::default().fg(self.p.text.to_color());
                let hang = " ".repeat(crate::style::width(&marker));
                self.prefix.push((marker, hang, style, false));
            }
            Tag::Table(_) => {
                self.flush();
                self.block_gap();
                self.table = Some(Table::default());
            }
            Tag::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.rows.push(Vec::new());
                }
            }
            Tag::TableRow => {
                if let Some(table) = self.table.as_mut() {
                    if table.header_rows == 0 || table.rows.last().map(|r| !r.is_empty()).unwrap_or(false) {
                        table.rows.push(Vec::new());
                    }
                }
            }
            Tag::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    table.cell.clear();
                }
            }
            Tag::Emphasis => self.inline.push(Style::default().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self.inline.push(Style::default().add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self.inline.push(Style::default().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                self.link = Some(crate::ui::clean(&dest_url).into_owned());
                self.inline.push(
                    Style::default()
                        .fg(self.p.accent.to_color())
                        .add_modifier(Modifier::UNDERLINED),
                );
            }
            Tag::Image { dest_url, .. } => {
                self.inline.push(
                    Style::default()
                        .fg(self.p.accent.to_color())
                        .add_modifier(Modifier::ITALIC),
                );
                self.link = Some(crate::ui::clean(&dest_url).into_owned());
            }
            Tag::Superscript => self.inline.push(Style::default().add_modifier(Modifier::BOLD)),
            Tag::Subscript => self.inline.push(Style::default().add_modifier(Modifier::ITALIC)),
            Tag::MetadataBlock(_)
            | Tag::FootnoteDefinition(_)
            | Tag::HtmlBlock
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush();
                self.block_gap();
            }
            TagEnd::Heading(_) => {
                self.inline.pop();
                self.flush();
                self.block_gap();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.prefix.pop();
            }
            TagEnd::CodeBlock => {
                self.code = None;
                self.flush();
                self.block_gap();
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.block_gap();
                }
            }
            TagEnd::Item => {
                self.flush();
                self.prefix.pop();
            }
            TagEnd::Table => {
                self.flush();
                let table = self.table.take().unwrap_or_default();
                self.draw_table(table);
                self.block_gap();
            }
            TagEnd::TableHead => {
                if let Some(table) = self.table.as_mut() {
                    table.header_rows = table.rows.len();
                }
            }
            TagEnd::TableRow => {}
            TagEnd::TableCell => {
                if let Some(table) = self.table.as_mut() {
                    let cell = table.cell.trim().to_string();
                    if let Some(row) = table.rows.last_mut() {
                        row.push(cell);
                    }
                    table.cell.clear();
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Superscript | TagEnd::Subscript => {
                self.inline.pop();
            }
            TagEnd::Link => {
                self.inline.pop();
                if let Some(url) = self.link.take() {
                    let suffix = format!(" ({url})");
                    if let Some(table) = self.table.as_mut() {
                        table.cell.push_str(&suffix);
                    } else {
                        let style = Style::default().fg(self.p.dim.to_color());
                        for ch in suffix.chars() {
                            self.push(ch, style);
                        }
                    }
                }
            }
            TagEnd::Image => {
                self.inline.pop();
                self.link = None;
            }
            TagEnd::MetadataBlock(_)
            | TagEnd::FootnoteDefinition
            | TagEnd::HtmlBlock
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition => {}
        }
    }

    fn text(&mut self, raw: &str) {
        let cleaned = crate::ui::clean(raw);
        let text = cleaned.as_ref();
        if self.table.is_some() {
            if let Some(table) = self.table.as_mut() {
                table.cell.push_str(text);
            }
            return;
        }
        if let Some(language) = self.code.clone() {
            let mut rest = text;
            while let Some(at) = rest.find('\n') {
                let (line, tail) = rest.split_at(at);
                self.code_line(line, &language);
                if self.cur.is_empty() {
                    self.emit(Vec::new());
                } else {
                    self.flush();
                }
                rest = &tail[1..];
            }
            if !rest.is_empty() {
                self.code_line(rest, &language);
            }
            return;
        }
        let style = self.style();
        let mut first = true;
        for line in text.split('\n') {
            if !first {
                self.break_line();
            }
            first = false;
            for ch in line.chars() {
                self.push(ch, style);
            }
        }
    }

    fn code_line(&mut self, line: &str, language: &str) {
        if matches!(language, "" | "text" | "default" | "plaintext") {
            let style = Style::default().fg(self.p.code.to_color());
            self.cur.extend(line.chars().map(|ch| (ch, style)));
            return;
        }
        for (piece, style) in highlight(line, language, self.p) {
            for ch in piece.chars() {
                self.push(ch, style);
            }
        }
    }

    fn push(&mut self, ch: char, style: Style) {
        self.cur.push((ch, style));
    }

    fn break_line(&mut self) {
        let cells = std::mem::take(&mut self.cur);
        self.emit(cells);
    }

    fn flush(&mut self) {
        if !self.cur.is_empty() {
            let cells = std::mem::take(&mut self.cur);
            self.emit(cells);
        }
    }

    /// A logical line into wrapped lines of the width, with the block's prefix down the left of each.
    fn emit(&mut self, cells: Cells) {
        let max_prefix = self.width.saturating_sub(1);
        let build_prefix =
            |entries: &[(String, String, Style, bool)], use_first: bool| -> (Vec<Span<'static>>, usize) {
                if max_prefix == 0 {
                    return (Vec::new(), 0);
                }
                let mut spans = Vec::new();
                let mut used_w = 0usize;
                for (i, (first_text, cont_text, style, already_used)) in entries.iter().enumerate() {
                    let is_innermost = i + 1 == entries.len();
                    let piece = if use_first && !*already_used && (is_innermost || first_text == cont_text) {
                        first_text.as_str()
                    } else {
                        cont_text.as_str()
                    };
                    if used_w >= max_prefix {
                        break;
                    }
                    let rem = max_prefix - used_w;
                    let fitted = if crate::style::width(piece) <= rem {
                        piece.to_string()
                    } else {
                        crate::style::fit(piece, rem)
                    };
                    used_w += crate::style::width(&fitted);
                    if !fitted.is_empty() {
                        spans.push(Span::styled(fitted, *style));
                    }
                }
                (spans, used_w)
            };
        let (first_prefix, first_width) = build_prefix(&self.prefix, true);
        let (cont_prefix, _cont_width) = build_prefix(&self.prefix, false);
        for entry in &mut self.prefix {
            entry.3 = true;
        }
        let room = self.width.saturating_sub(first_width).max(1);
        let mut first = true;
        for line in wrap_cells(cells, room) {
            let pfx = if first { &first_prefix } else { &cont_prefix };
            if !pfx.is_empty() {
                let mut spans = pfx.clone();
                spans.extend(spans_of(&line));
                self.out.push(Line::from(spans));
            } else {
                self.out.push(Line::from(spans_of(&line)));
            }
            first = false;
        }
    }

    /// An empty line between blocks, at most one, and never at the top.
    fn block_gap(&mut self) {
        if self.out.last().map(|l| l.width() > 0).unwrap_or(false) {
            self.out.push(Line::default());
        }
    }

    fn dim_italic(&self) -> Style {
        Style::default()
            .fg(self.p.dim.to_color())
            .add_modifier(Modifier::ITALIC)
    }

    fn draw_table(&mut self, table: Table) {
        if table.rows.is_empty() {
            return;
        }
        let columns = table.rows.iter().map(|r| r.len()).max().unwrap_or(0);
        if columns == 0 {
            return;
        }
        // At narrow widths, a box cannot fit: show each cell in order, wrapped.
        if self.width < 3 * columns + 1 + columns * 3 {
            for row in table.rows {
                for cell in row {
                    let style = Style::default().fg(self.p.text.to_color());
                    self.emit(cell.chars().map(|ch| (ch, style)).collect());
                }
            }
            return;
        }
        let room = self.width - (3 * columns + 1);
        let natural: Vec<usize> = (0..columns)
            .map(|c| {
                table
                    .rows
                    .iter()
                    .filter_map(|r| r.get(c))
                    .map(|t| crate::style::width(t))
                    .max()
                    .unwrap_or(1)
            })
            .collect();
        let mut widths = natural;
        while widths.iter().sum::<usize>() > room {
            let widest = (0..columns).max_by_key(|c| widths[*c]).unwrap_or(0);
            if widths[widest] <= 3 {
                break;
            }
            widths[widest] -= 1;
        }
        let border = Style::default().fg(self.p.rule.to_color());
        let edge = |left: &str, mid: &str, right: &str| -> Line<'static> {
            let mut text = String::from(left);
            for (i, w) in widths.iter().enumerate() {
                text.push_str(&"─".repeat(w + 2));
                text.push_str(if i + 1 < widths.len() { mid } else { right });
            }
            Line::from(Span::styled(text, border))
        };
        self.out.push(edge("┌", "┬", "┐"));
        for (i, row) in table.rows.iter().enumerate() {
            let header = i < table.header_rows.max(1);
            let mut cells: Vec<Vec<Span<'static>>> = Vec::new();
            for (c, w) in widths.iter().enumerate() {
                let text = row.get(c).cloned().unwrap_or_default();
                let mut style = Style::default().fg(self.p.text.to_color());
                if header {
                    style = style.add_modifier(Modifier::BOLD);
                }
                let lines = crate::style::wrap_text(&text, *w);
                cells.push(
                    lines
                        .iter()
                        .map(|l| {
                            let left = if header {
                                w.saturating_sub(crate::style::width(l)) / 2
                            } else {
                                0
                            };
                            Span::styled(crate::style::pad(&format!("{}{l}", " ".repeat(left)), *w), style)
                        })
                        .collect(),
                );
            }
            let height = cells.iter().map(Vec::len).max().unwrap_or(1).max(1);
            for row_line in 0..height {
                let mut spans = vec![Span::styled("│", border)];
                for (column, cell) in cells.iter().enumerate() {
                    spans.push(Span::styled(" ", border));
                    spans.push(
                        cell.get(row_line)
                            .cloned()
                            .unwrap_or_else(|| Span::raw(" ".repeat(widths[column]))),
                    );
                    spans.push(Span::styled(" │", border));
                }
                self.out.push(Line::from(spans));
            }
            if i + 1 < table.rows.len() {
                self.out.push(edge("├", "┼", "┤"));
            }
        }
        self.out.push(edge("└", "┴", "┘"));
    }

    fn finish(&mut self) {
        self.flush();
        while self.out.last().map(|l| l.width() == 0).unwrap_or(false) {
            self.out.pop();
        }
    }
}

fn heading_number(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn heading_style(level: u8, p: &Palette) -> Style {
    let base = Style::default().fg(p.text.to_color());
    match level {
        1 => base.add_modifier(Modifier::BOLD | Modifier::ITALIC | Modifier::UNDERLINED),
        _ => base.add_modifier(Modifier::BOLD),
    }
}

/// A line's cells as spans, runs of the same style joined.
fn spans_of(cells: &[(char, Style)]) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut style = Style::default();
    for (ch, s) in cells {
        if !run.is_empty() && *s != style {
            out.push(Span::styled(std::mem::take(&mut run), style));
        }
        style = *s;
        run.push(*ch);
    }
    if !run.is_empty() {
        out.push(Span::styled(run, style));
    }
    out
}

/// Wrap styled cells to `width` cells in O(L) time, keeping extended grapheme clusters intact.
fn wrap_cells(cells: Cells, width: usize) -> Vec<Cells> {
    let width = width.max(1);
    let text: String = cells.iter().map(|(c, _)| *c).collect();
    if text.trim().is_empty() {
        return vec![Vec::new()];
    }
    // Group scalar cells into extended grapheme clusters: (cell_start, cell_end, display_width, is_ws).
    let mut clusters: Vec<(usize, usize, usize, bool)> = Vec::new();
    let mut byte_to_cluster = vec![0usize; text.len() + 1];
    let mut cell_idx = 0usize;
    for (byte_start, g) in text.grapheme_indices(true) {
        let cluster_idx = clusters.len();
        let char_count = g.chars().count();
        let display_width = UnicodeWidthStr::width(g);
        let is_ws = g.chars().all(char::is_whitespace);
        clusters.push((cell_idx, cell_idx + char_count, display_width, is_ws));
        for slot in byte_to_cluster.iter_mut().skip(byte_start).take(g.len()) {
            *slot = cluster_idx;
        }
        cell_idx += char_count;
    }
    byte_to_cluster[text.len()] = clusters.len();

    let mut out: Vec<Cells> = Vec::new();
    let mut line: Cells = Vec::new();
    let mut line_width = 0usize;
    let mut cursor = 0usize;
    for (start, end) in word_ranges(&text) {
        let mut from = byte_to_cluster[start].max(cursor);
        let to = if end < text.len() && byte_to_cluster[end] == byte_to_cluster[end.saturating_sub(1)] && end > start {
            (byte_to_cluster[end] + 1).min(clusters.len())
        } else {
            byte_to_cluster[end]
        };
        cursor = cursor.max(to);
        if line.is_empty() {
            while from < to && clusters[from].3 {
                from += 1;
            }
        }
        if from >= to {
            continue;
        }
        let mut remaining_width: usize = clusters[from..to].iter().map(|c| c.2).sum();
        if line_width > 0 && line_width + remaining_width > width {
            out.push(std::mem::take(&mut line));
            line_width = 0;
            while from < to && clusters[from].3 {
                remaining_width = remaining_width.saturating_sub(clusters[from].2);
                from += 1;
            }
        }
        while from < to && line_width + remaining_width > width {
            let room = width - line_width;
            if room == 0 {
                out.push(std::mem::take(&mut line));
                line_width = 0;
                continue;
            }
            let mut took = 0usize;
            let mut used = 0usize;
            while from + took < to {
                let w = clusters[from + took].2;
                if used + w > room {
                    break;
                }
                used += w;
                took += 1;
            }
            if took == 0 {
                if !line.is_empty() {
                    out.push(std::mem::take(&mut line));
                    line_width = 0;
                } else {
                    // A two-column grapheme cannot fit in a one-column viewport.
                    // Replace it rather than looping forever or overflowing.
                    out.push(vec![('\u{fffd}', cells[clusters[from].0].1)]);
                    remaining_width = remaining_width.saturating_sub(clusters[from].2);
                    from += 1;
                }
                continue;
            }
            let cell_start = clusters[from].0;
            let cell_end = clusters[from + took - 1].1;
            line.extend(cells[cell_start..cell_end].iter().cloned());
            out.push(std::mem::take(&mut line));
            line_width = 0;
            remaining_width = remaining_width.saturating_sub(used);
            from += took;
        }
        if from < to {
            let cell_start = clusters[from].0;
            let cell_end = clusters[to - 1].1;
            line_width += remaining_width;
            line.extend(cells[cell_start..cell_end].iter().cloned());
        }
    }
    if !line.is_empty() || out.is_empty() {
        out.push(line);
    }
    out
}

// ---- code highlighting ------------------------------------------------------------------------------------------ #
const KEYWORDS: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "crate",
    "def",
    "default",
    "do",
    "dyn",
    "elif",
    "else",
    "enum",
    "except",
    "export",
    "extern",
    "false",
    "finally",
    "fn",
    "for",
    "from",
    "func",
    "go",
    "if",
    "impl",
    "import",
    "in",
    "interface",
    "is",
    "lambda",
    "let",
    "loop",
    "match",
    "mod",
    "move",
    "mut",
    "new",
    "nil",
    "none",
    "not",
    "null",
    "or",
    "package",
    "pass",
    "pub",
    "raise",
    "return",
    "select",
    "self",
    "static",
    "struct",
    "super",
    "switch",
    "throw",
    "trait",
    "true",
    "try",
    "type",
    "typeof",
    "unsafe",
    "use",
    "var",
    "void",
    "where",
    "while",
    "with",
    "yield",
];

fn comment_markers(language: &str) -> (&'static [&'static str], bool) {
    match language {
        "python" | "py" | "bash" | "sh" | "shell" | "zsh" | "ruby" | "rb" | "yaml" | "yml" | "toml" | "make"
        | "dockerfile" | "perl" | "r" | "elixir" | "ex" => (&["#"], false),
        "sql" | "lua" | "haskell" | "hs" => (&["--"], true),
        "html" | "xml" | "markdown" | "md" => (&["<!--"], false),
        _ => (&["//"], true),
    }
}

/// `line` of `language` as (piece, style) runs: comments, strings, numbers and keywords in the palette's few
/// colours, the rest as code. Good enough for every language without a grammar of each.
pub fn highlight<'l>(line: &'l str, language: &str, p: &Palette) -> Vec<(&'l str, Style)> {
    let code = Style::default().fg(p.text.to_color());
    let keyword = Style::default().fg(p.accent.to_color()).add_modifier(Modifier::BOLD);
    let string = Style::default().fg(p.string.to_color());
    let number = Style::default().fg(p.num.to_color());
    let comment = Style::default().fg(p.dim.to_color()).add_modifier(Modifier::ITALIC);
    let (markers, supports_c_block) = comment_markers(language);
    let is_rust = language.eq_ignore_ascii_case("rs") || language.eq_ignore_ascii_case("rust");
    let bytes = line.as_bytes();
    let mut out: Vec<(&'l str, Style)> = Vec::new();
    let mut i = 0;
    let mut plain = 0;
    let cut = |out: &mut Vec<(&'l str, Style)>, plain: &mut usize, i: usize| {
        if i > *plain {
            out.push((&line[*plain..i], code));
        }
        *plain = i;
    };
    while i < bytes.len() {
        let rest = &line[i..];
        if markers.iter().any(|m| *m != "<!--" && rest.starts_with(m)) {
            cut(&mut out, &mut plain, i);
            out.push((&line[i..], comment));
            return out;
        }
        if markers.contains(&"<!--") && rest.starts_with("<!--") {
            cut(&mut out, &mut plain, i);
            let end = rest.find("-->").map(|e| i + e + 3).unwrap_or(line.len());
            out.push((&line[i..end], comment));
            i = end;
            plain = i;
            continue;
        }
        if supports_c_block && rest.starts_with("/*") {
            cut(&mut out, &mut plain, i);
            let end = rest.find("*/").map(|e| i + e + 2).unwrap_or(line.len());
            out.push((&line[i..end], comment));
            i = end;
            plain = i;
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        let rust_lifetime = ch == '\'' && is_rust && !is_rust_char_literal(rest);
        if (ch == '"' || ch == '\'' || ch == '`') && !rust_lifetime {
            cut(&mut out, &mut plain, i);
            // to the matching quote, escapes included; to the end of the line if it never closes
            let mut end = line.len();
            let mut escaped = false;
            for (at, c) in line[i + ch.len_utf8()..].char_indices() {
                let at = i + ch.len_utf8() + at;
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == ch {
                    end = at + c.len_utf8();
                    break;
                }
            }
            out.push((&line[i..end], string));
            i = end;
            plain = i;
            continue;
        }
        if ch.is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            cut(&mut out, &mut plain, i);
            let mut end = i;
            for c in line[i..].chars() {
                if !(c.is_ascii_alphanumeric() || c == '.' || c == '_') {
                    break;
                }
                end += c.len_utf8();
            }
            out.push((&line[i..end], number));
            i = end;
            plain = i;
            continue;
        }
        if ch.is_alphabetic() || ch == '_' {
            let mut end = i;
            for c in line[i..].chars() {
                if !(c.is_alphanumeric() || c == '_') {
                    break;
                }
                end += c.len_utf8();
            }
            let word = &line[i..end];
            if KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(word)) {
                cut(&mut out, &mut plain, i);
                out.push((word, keyword));
                plain = end;
            }
            i = end;
            continue;
        }
        i += ch.len_utf8();
    }
    if plain < line.len() {
        out.push((&line[plain..], code));
    }
    out
}

fn is_rust_char_literal(rest: &str) -> bool {
    let mut chars = rest.chars();
    if chars.next() != Some('\'') {
        return false;
    }
    match chars.next() {
        Some('\\') => {
            for c in chars {
                if c == '\'' {
                    return true;
                }
                if c.is_whitespace() {
                    return false;
                }
            }
            false
        }
        Some(c) if c != '\'' => chars.next() == Some('\''),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::Palette;

    fn plain(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect()
    }

    fn render_plain(text: &str, width: usize) -> Vec<String> {
        let mut out = plain(&render(text, width, &Palette::dark()));
        while out.last().map(|l| l.is_empty()).unwrap_or(false) {
            out.pop();
        }
        out
    }

    #[test]
    fn narrow_unicode_and_tables_stay_within_the_viewport() {
        let p = Palette::dark();
        assert!(render("hello", 0, &p).is_empty());
        for width in 1..=15 {
            for text in [
                "你好世界",
                "> > hello 世界",
                "| Name | Value |\n|---|---|\n| 你好 | `long` |",
            ] {
                let lines = render(text, width, &p);
                assert!(
                    lines.iter().all(|line| line.width() <= width),
                    "width {width}: {lines:?}"
                );
            }
        }
        assert!(render_plain("| A | B |\n|---|---|\n| x | `code` |", 8)
            .join("")
            .contains("code"));
    }

    #[test]
    fn code_preserves_blank_lines() {
        assert!(render_plain("```rust\nlet x = 1;\n\nlet y = 2;\n```", 40)
            .windows(3)
            .any(|w| w[0].contains("let x") && w[1].is_empty() && w[2].contains("let y")));
    }

    #[test]
    fn headings_lose_their_hashes_and_are_styled() {
        let p = Palette::dark();
        let lines = render("# Title\n\n## Second\n", 40, &p);
        let text = plain(&lines);
        assert_eq!(text[0], "Title");
        assert!(text.iter().any(|l| l == "Second"));
        let h1 = lines[0].spans[0].style;
        assert!(h1.add_modifier.contains(Modifier::BOLD));
        assert!(h1.add_modifier.contains(Modifier::ITALIC));
        assert!(h1.add_modifier.contains(Modifier::UNDERLINED));
        let h2 = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content == "Second"))
            .unwrap();
        assert!(h2.spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert!(!h2.spans[0].style.add_modifier.contains(Modifier::UNDERLINED));
        assert!(!text.iter().any(|l| l.starts_with('#')));
    }

    #[test]
    fn a_code_block_is_unindented_and_coloured_without_a_language_label() {
        let p = Palette::dark();
        let lines = render("```rust\nfn main() {}\n```\n", 40, &p);
        let text = plain(&lines);
        assert_eq!(text, ["fn main() {}"], "{text:?}");
        // the keyword and the rest are told apart by colour
        let code = lines
            .iter()
            .find(|l| l.spans.iter().any(|s| s.content == "fn"))
            .unwrap();
        let colours: Vec<_> = code.spans.iter().map(|s| s.style.fg).collect();
        assert!(colours.windows(2).any(|w| w[0] != w[1]), "more than one colour");
        let plain_code = render("```text\n42 # plain\n```", 40, &p);
        assert_eq!(plain(&plain_code), ["42 # plain"]);
        assert_eq!(plain_code[0].spans[0].style.fg, Some(p.code.to_color()));
    }

    #[test]
    fn an_unclosed_fence_still_renders_as_code() {
        let text = "```python\ndef f():\n    return 1\n";
        let lines = render_plain(text, 40);
        assert!(lines.iter().any(|l| l.contains("def f():")));
    }

    #[test]
    fn lists_are_dashed_or_numbered_and_nest() {
        let text = "- one\n- two\n  - two a\n\n1. first\n2. second\n";
        let lines = render_plain(text, 40);
        assert!(lines.iter().any(|l| l == "- one"), "{lines:?}");
        assert!(lines.iter().any(|l| l == "- two"), "{lines:?}");
        assert!(lines.iter().any(|l| l.trim_start() == "- two a"), "{lines:?}");
        assert!(lines.iter().any(|l| l == "1. first"), "{lines:?}");
        assert!(lines.iter().any(|l| l == "2. second"), "{lines:?}");
        // the nested item is indented under its parent
        let nested = lines.iter().find(|l| l.contains("two a")).unwrap();
        assert!(nested.starts_with("  "), "{nested:?}");
    }

    #[test]
    fn task_lists_show_their_box() {
        let lines = render_plain("- [x] done\n- [ ] todo\n", 40);
        assert_eq!(lines, ["- [x] done", "- [ ] todo"]);
    }

    #[test]
    fn block_quotes_hang_off_a_rule() {
        // a quote is one paragraph: its lines run together, as Markdown reads them
        let lines = render_plain("> quoted\n> more\n", 40);
        assert_eq!(lines, ["▌ quoted more"]);
        // and it wraps under the rule, every line carrying it
        let lines = render_plain("> one two three four five six\n", 12);
        assert!(lines.len() > 1, "{lines:?}");
        assert!(lines.iter().all(|l| l.starts_with("▌ ")), "{lines:?}");
        assert!(lines.iter().all(|l| l.chars().count() <= 12), "{lines:?}");
    }

    #[test]
    fn a_rule_is_three_dashes() {
        assert_eq!(render_plain("a\n\n---\n\nb\n", 40), ["a", "", "---", "", "b"]);
    }

    #[test]
    fn tables_are_drawn_in_boxes() {
        let text = "| Name | Value |\n|---|---|\n| one | 1 |\n| two | 22 |\n";
        let lines = render_plain(text, 60);
        assert!(lines.first().unwrap().starts_with('┌'));
        assert!(lines.last().unwrap().starts_with('└'));
        assert!(
            lines.iter().any(|l| l.contains("Name") && l.contains("Value")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.contains("one") && l.contains("1")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("two") && l.contains("22")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains('┼')), "a rule under the header");
        // the columns line up: every row is the same width
        let widths: Vec<usize> = lines
            .iter()
            .filter(|l| l.starts_with('│'))
            .map(|l| l.chars().count())
            .collect();
        assert!(widths.windows(2).all(|w| w[0] == w[1]), "{widths:?}");
    }

    #[test]
    fn inline_code_bold_italic_and_links() {
        let p = Palette::dark();
        let lines = render("plain **bold** *italic* `code` [link](https://x.test)", 100, &p);
        let text = plain(&lines).join("");
        assert!(text.contains("bold"));
        assert!(text.contains("italic"));
        assert!(text.contains("code"));
        assert!(text.contains("link (https://x.test)"), "{text:?}");
        let bold = lines[0].spans.iter().find(|s| s.content == "bold").unwrap();
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        let italic = lines[0].spans.iter().find(|s| s.content == "italic").unwrap();
        assert!(italic.style.add_modifier.contains(Modifier::ITALIC));
        let code = lines[0].spans.iter().find(|s| s.content == "code").unwrap();
        assert_eq!(code.style.fg, Some(p.code.to_color()));
    }

    #[test]
    fn text_wraps_to_the_width() {
        for line in render_plain("one two three four five six seven", 10) {
            assert!(line.chars().count() <= 10, "{line:?}");
        }
        let lines = render_plain("one two three four five six seven", 10);
        assert_eq!(lines.concat().replace(' ', ""), "onetwothreefourfivesixseven");
    }

    #[test]
    fn cjk_text_wraps_between_characters() {
        let lines = render_plain("这是一个很长的句子", 6);
        assert!(lines.len() > 1, "{lines:?}");
        for line in &lines {
            assert!(line.chars().count() <= 3, "{line:?}");
        }
        assert_eq!(lines.concat(), "这是一个很长的句子");
    }

    #[test]
    fn paragraphs_are_separated_by_one_blank_line() {
        let lines = render_plain("first\n\nsecond\n\n\nthird", 40);
        assert_eq!(lines, ["first", "", "second", "", "third"]);
    }

    #[test]
    fn empty_text_renders_nothing() {
        assert!(render("", 40, &Palette::dark()).is_empty());
        assert!(render("   \n\n ", 40, &Palette::dark()).is_empty());
    }

    #[test]
    fn terminal_control_sequences_from_the_model_are_cleaned() {
        let text = "\x1b[31mred\x1b[0m \x1b]0;title\x07text";
        let out = render_plain(text, 40).join("");
        assert_eq!(out, "red text");
    }

    #[test]
    fn html_entities_decoding_to_controls_are_sanitized_in_text_and_links() {
        // Numeric HTML entities that decode to ESC (0x1b), BEL (0x07), and C1 CSI (0x9b)
        // must never survive Markdown rendering.
        let out = render_plain(
            "a&#x1b;[31mred&#27;[0m b&#x9b;31m [click](https://ex.test/&#x1b;]0;pwn&#x07;)",
            80,
        )
        .join("");
        assert!(!out.contains('\x1b'), "raw ESC leaked: {out:?}");
        assert!(!out.contains('\x07'), "raw BEL leaked: {out:?}");
        assert!(!out.contains('\u{009b}'), "raw C1 CSI leaked: {out:?}");
        assert!(out.contains("ared b"), "unexpected text: {out:?}");
        assert!(out.contains("click (https://ex.test/)"), "unexpected link: {out:?}");
    }

    #[test]
    fn highlighting_tells_the_parts_of_a_line_apart() {
        let p = Palette::dark();
        let parts = highlight("let x = 42; // the answer", "rust", &p);
        let joined: String = parts.iter().map(|(t, _)| *t).collect();
        assert_eq!(joined, "let x = 42; // the answer");
        let comment = parts.last().unwrap();
        assert_eq!(comment.0, "// the answer");
        assert!(comment.1.add_modifier.contains(Modifier::ITALIC));
        assert!(parts
            .iter()
            .any(|(t, s)| *t == "42" && *s == Style::default().fg(p.num.to_color())));
        assert!(parts
            .iter()
            .any(|(t, s)| *t == "let" && *s == Style::default().fg(p.accent.to_color()).add_modifier(Modifier::BOLD)));
        // python and bash comment with #
        assert_eq!(highlight("x = 1  # note", "python", &p).last().unwrap().0, "# note");
        assert_eq!(highlight("echo hi  # note", "bash", &p).last().unwrap().0, "# note");
        // a string is one piece, escapes and all
        let parts = highlight(r#"let s = "a \" b";"#, "rust", &p);
        assert!(parts.iter().any(|(t, _)| *t == r#""a \" b""#), "{parts:?}");
        // nothing is lost on a line with every kind in it
        let line = "if (x >= 3.5) { print(\"hi\") } /* c */";
        let joined: String = highlight(line, "js", &p).iter().map(|(t, _)| *t).collect();
        assert_eq!(joined, line);
    }

    #[test]
    fn cells_wrap_by_display_width_not_by_count() {
        let style = Style::default();
        let cells: Cells = "你好世界".chars().map(|c| (c, style)).collect();
        let lines = wrap_cells(cells, 4);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].iter().map(|(c, _)| *c).collect::<String>(), "你好");
        assert_eq!(lines[1].iter().map(|(c, _)| *c).collect::<String>(), "世界");

        // Grapheme clusters (ZWJ emoji and combining marks) stay atomic when wrapping.
        let emoji_cells: Cells = "👩‍💻❤️".chars().map(|c| (c, style)).collect();
        let emoji_lines = wrap_cells(emoji_cells, 2);
        assert_eq!(emoji_lines.len(), 2);
        assert_eq!(emoji_lines[0].iter().map(|(c, _)| *c).collect::<String>(), "👩‍💻");
        assert_eq!(emoji_lines[1].iter().map(|(c, _)| *c).collect::<String>(), "❤️");
    }

    #[test]
    fn spans_join_runs_of_the_same_style() {
        let a = Style::default();
        let b = Style::default().add_modifier(Modifier::BOLD);
        let cells = vec![('a', a), ('b', a), ('c', b), ('d', b), ('e', a)];
        let spans = spans_of(&cells);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].content, "ab");
        assert_eq!(spans[1].content, "cd");
        assert_eq!(spans[2].content, "e");
        assert!(spans[1].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn wrapped_lists_use_hanging_indent_and_blockquotes_keep_gutter() {
        let p = Palette::dark();
        let list_lines = render("- one two three four five", 12, &p);
        let texts: Vec<String> = list_lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(texts.len() >= 2, "expected wrapped list: {texts:?}");
        assert!(texts[0].starts_with("- "), "{texts:?}");
        assert!(texts[1].starts_with("  "), "continuation should hang-indent: {texts:?}");
        assert!(!texts[1].starts_with("- "), "{texts:?}");

        let quote_lines = render("> alpha beta gamma delta", 12, &p);
        let qtexts: Vec<String> = quote_lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(qtexts.len() >= 2, "expected wrapped quote: {qtexts:?}");
        assert!(qtexts.iter().all(|l| l.starts_with("▌ ")), "{qtexts:?}");
    }

    #[test]
    fn tables_keep_links_and_highlight_handles_block_comments_html_and_rust_lifetimes() {
        let p = Palette::dark();
        let table = render(
            "| Name | Ref |\n| --- | --- |\n| docs | [site](https://example.com) |",
            60,
            &p,
        );
        let joined: String = table
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("site (https://example.com)"), "{joined}");

        let dim = Style::default().fg(p.dim.to_color()).add_modifier(Modifier::ITALIC);
        let string = Style::default().fg(p.string.to_color());
        let rs_block = highlight("let x = /* note */ 1;", "rust", &p);
        assert!(
            rs_block.iter().any(|(t, s)| *t == "/* note */" && *s == dim),
            "{rs_block:?}"
        );

        let html = highlight("<div><!-- hi --></div>", "html", &p);
        assert!(html.iter().any(|(t, s)| *t == "<!-- hi -->" && *s == dim), "{html:?}");

        let lifetime = highlight("fn f<'a>(s: &'a str) -> char { 'x' }", "rust", &p);
        assert!(
            !lifetime.iter().any(|(t, s)| t.contains("str)") && *s == string),
            "lifetime must not swallow line as string: {lifetime:?}"
        );
        assert!(
            lifetime.iter().any(|(t, s)| *t == "'x'" && *s == string),
            "char literal should still highlight as string: {lifetime:?}"
        );
    }
}
