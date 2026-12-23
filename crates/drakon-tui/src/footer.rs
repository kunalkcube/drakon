//! The detailed TUI footer. Only layout depends on screen width; Git and usage come from the bridge.

use crate::stats::{tokens, FooterStyle, Usage};
use crate::style::{fit, width};
use crate::tui::InputScreen;
use drakon_core::gitflow::RepoBrief;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

#[derive(Default)]
pub struct Footer {
    pub style: FooterStyle,
    pub directory: String,
    pub repo: Option<RepoBrief>,
    pub connection: String,
    pub usage: Usage,
    pub window: Option<u64>,
    cached: Option<(CounterKey, Line<'static>)>,
}

/// Only the numeric row is static during streaming. The heading is also used for live hints.
#[derive(PartialEq)]
struct CounterKey {
    width: usize,
    level: Option<f64>,
    window: Option<u64>,
    usage: Usage,
    style: Style,
    pressure: Style,
}

/// Fit untrusted names on one row, including names with tabs or line breaks.
pub fn label(text: &str) -> String {
    crate::ui::clean(text).replace(['\n', '\t'], " ")
}

pub(crate) fn join<'a>(cols: usize, left: Vec<Span<'a>>, right: Vec<Span<'a>>) -> Line<'a> {
    let used = left.iter().chain(&right).map(Span::width).sum::<usize>();
    let mut spans = left;
    spans.push(Span::raw(" ".repeat(cols.saturating_sub(used))));
    spans.extend(right);
    Line::from(spans)
}

impl Footer {
    pub(crate) fn heading<'a>(&self, screen: &InputScreen<'a>, cols: usize) -> Line<'a> {
        let p = screen.palette;
        let dim = Style::default().fg(p.dim.to_color());
        let pad = if cols >= 56 { "  " } else { " " };
        let room = cols.saturating_sub(2 * pad.len());
        let mut left = vec![Span::raw(pad)];
        let mut right = vec![];
        // Search, errors, shell and Vim hints keep their place; the static shortcut hint needs no row.
        if !screen.hint.is_empty() {
            left.extend(screen.hint.iter().cloned());
        } else {
            let half = room / 2;
            let short = self.directory.rsplit('/').next().unwrap_or_default();
            let branch = self
                .repo
                .as_ref()
                .map_or(String::new(), |repo| format!("  ⎇ {}", repo.branch));
            let path = if width(&self.directory) + width(&branch) > half && !short.is_empty() {
                short
            } else {
                &self.directory
            };
            let path = fit(path, half.saturating_sub(width(&branch).min(half / 2)));
            let branch = fit(&branch, half.saturating_sub(width(&path)));
            let used = width(&path) + width(&branch);
            left.push(Span::styled(path, Style::default().fg(p.text.to_color())));
            left.push(Span::styled(branch, dim));
            if let Some(repo) = &self.repo {
                if repo.added > 0 || repo.deleted > 0 {
                    let plus = format!(" +{}", repo.added);
                    let minus = format!(" -{}", repo.deleted);
                    if used + plus.len() + minus.len() <= half {
                        left.push(Span::styled(plus, Style::default().fg(p.add.to_color())));
                        left.push(Span::styled(minus, Style::default().fg(p.del.to_color())));
                    }
                }
            }
        }
        let available = cols.saturating_sub(left.iter().map(Span::width).sum::<usize>() + 2 + pad.len());
        let model = &screen.model;
        let name = format!("({}) ", self.connection);
        if !self.connection.is_empty() && width(&name) + width(model) <= available {
            right.push(Span::styled(name, dim));
        }
        let mut shown = fit(model, available);
        if width(model) > available {
            if let Some((id, effort)) = model.rsplit_once(" · ") {
                let suffix = format!(" · {effort}");
                if available > width(&suffix) + 3 {
                    shown = fit(id.rsplit('/').next().unwrap_or(id), available - width(&suffix)) + &suffix;
                }
            }
        }
        right.push(Span::styled(shown, Style::default().fg(p.text.to_color())));
        right.push(Span::raw(pad));
        join(cols, left, right)
    }

    pub(crate) fn counters(&mut self, screen: &InputScreen<'_>, width: usize) -> &Line<'static> {
        let p = screen.palette;
        let dim = Style::default().fg(p.dim.to_color());
        let key = CounterKey {
            width,
            level: screen.level,
            window: self.window,
            usage: self.usage,
            style: dim,
            pressure: if screen.level.is_some_and(|n| n >= 0.85) {
                Style::default().fg(p.warn.to_color())
            } else {
                dim
            },
        };
        if self.cached.as_ref().is_some_and(|(old, _)| *old != key) {
            self.cached = None;
        }
        &self
            .cached
            .get_or_insert_with(|| {
                let line = key.render();
                (key, line)
            })
            .1
    }
}

impl CounterKey {
    fn render(&self) -> Line<'static> {
        let cols = self.width;
        let pad = if cols >= 56 { "  " } else { " " };
        let level = self.level.unwrap_or_default().clamp(0.0, 1.0);
        let mut pct = if self.level.is_some() {
            format!("{:.1}%", level * 100.0)
        } else {
            String::new()
        };
        if let Some(window) = self.window.filter(|&n| n > 0) {
            if pct.is_empty() {
                pct.push_str("0%");
            }
            pct.push('/');
            let capacity = tokens(window);
            if let Some(thousands) = capacity.strip_suffix(".0k") {
                pct.push_str(thousands);
                pct.push('k');
            } else {
                pct.push_str(&capacity);
            }
        }
        if !pct.is_empty() {
            pct.insert_str(0, "CTX ");
        }
        let u = self.usage;
        let space = if cols >= 72 { " " } else { "" };
        let pair = format!("↑{space}{}  ↓{space}{}", tokens(u.input), tokens(u.output));
        let mut free = cols.saturating_sub(2 * pad.len() + 2 + width(&pct) + width(&pair));
        // Reserve the most useful fields first, then display them in a stable order.
        let mut reserve = |text: String| {
            let n = width(&text) + 2;
            if n > free {
                return None;
            }
            free -= n;
            Some(text)
        };
        let cost = u.cost().and_then(&mut reserve);
        let hit = u.cache_hit().and_then(&mut reserve);
        let read = (u.cached > 0)
            .then(|| format!("R {}", tokens(u.cached)))
            .and_then(&mut reserve);
        let write = (u.written > 0)
            .then(|| format!("W {}", tokens(u.written)))
            .and_then(&mut reserve);
        let mut totals = pair;
        for field in [read, write, hit, cost].into_iter().flatten() {
            totals.push_str("  ");
            totals.push_str(&field);
        }
        let start = cols.saturating_sub(pad.len() + width(&pct));
        let left = vec![
            Span::raw(pad),
            Span::styled(fit(&totals, start.saturating_sub(pad.len() + 1)), self.style),
        ];
        let right = vec![Span::styled(pct, self.pressure), Span::raw(pad)];
        join(cols, left, right)
    }
}
