//! Display-only counters. A turn spans all model steps between two submissions, not just the last request.

use crate::style::{fit, width, Palette};
use crate::ui::kfmt;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FooterStyle {
    Minimal,
    Compact,
    #[default]
    Detailed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TurnStats {
    Off,
    #[default]
    Compact,
    Detailed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    pub written: u64,
    pub calls: u64,
    pub tools: u64,
    /// Millionths of a dollar at list prices; None when a part of the cost is not known.
    cost: Option<u64>,
    model_ms: u64,
}

impl Usage {
    pub fn read(meta: &Map<String, Value>) -> Self {
        let count = |key: &str| meta.get(key).and_then(Value::as_u64).unwrap_or(0);
        let scaled =
            |key: &str, scale: f64| (meta.get(key).and_then(Value::as_f64).unwrap_or(0.0) * scale).round() as u64;
        Self {
            input: count("input_tokens"),
            output: count("output_tokens"),
            cached: count("cached_tokens"),
            written: count("cache_write_tokens"),
            calls: count("model_calls"),
            tools: count("tool_calls"),
            cost: meta
                .get("spent_usd")
                .and_then(Value::as_f64)
                .map(|usd| (usd * 1e6).round() as u64),
            model_ms: scaled("model_latency_s", 1000.0),
        }
    }

    pub fn since(self, before: Self) -> Self {
        Self {
            input: self.input.saturating_sub(before.input),
            output: self.output.saturating_sub(before.output),
            cached: self.cached.saturating_sub(before.cached),
            written: self.written.saturating_sub(before.written),
            calls: self.calls.saturating_sub(before.calls),
            tools: self.tools.saturating_sub(before.tools),
            // Nothing was spent before the first call.
            cost: self
                .cost
                .zip(before.cost.or((before.calls == 0).then_some(0)))
                .map(|(now, then)| now.saturating_sub(then)),
            model_ms: self.model_ms.saturating_sub(before.model_ms),
        }
    }

    /// The cost, once there is one.
    pub(crate) fn cost(self) -> Option<String> {
        let cost = self.cost.filter(|_| self.calls > 0)?;
        Some(drakon_core::prices::format_usd(cost as f64 / 1e6))
    }

    pub(crate) fn cache_hit(self) -> Option<String> {
        (self.input > 0 && self.cached > 0)
            .then(|| format!("CH {:.1}%", 100.0 * self.cached as f64 / self.input as f64))
    }
}

pub(crate) fn tokens(n: u64) -> String {
    if (1_000..1_000_000).contains(&n) {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        kfmt(n as f64)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Receipt {
    pub usage: Usage,
    pub elapsed_ms: u64,
    pub ttft_ms: Option<u64>,
    pub time: String,
    pub files: usize,
    pub added: u64,
    pub deleted: u64,
}

impl Receipt {
    pub fn new(usage: Usage, elapsed: f64) -> Self {
        Self {
            usage,
            elapsed_ms: (elapsed * 1000.0).round() as u64,
            time: chrono::Local::now().format("%H:%M:%S").to_string(),
            ..Self::default()
        }
    }

    pub fn changes(&mut self, files: &[Value]) {
        self.files = files.len();
        for file in files {
            self.added += file["added"].as_u64().unwrap_or(0);
            self.deleted += file["deleted"].as_u64().unwrap_or(0);
        }
    }

    pub(crate) fn render(&self, room: usize, detailed: bool, palette: &Palette, out: &mut Vec<Line<'static>>) {
        let dim = Style::default().fg(palette.dim.to_color());
        let accent = Style::default().fg(palette.accent.to_color());
        let u = self.usage;
        let model_secs = u.model_ms as f64 / 1000.0;
        let elapsed = self.elapsed_ms as f64 / 1000.0;
        let duration = if elapsed >= 60.0 {
            crate::tui::duration(elapsed)
        } else {
            format!("{elapsed:.1}s")
        };
        let mut spans = vec![
            Span::styled(" ╰─ ", Style::default().fg(palette.rule.to_color())),
            Span::styled("✓ ", Style::default().fg(palette.add.to_color())),
            Span::styled(fit(&duration, room.saturating_sub(6)), dim),
        ];
        let narrow = room < 50;
        let mut used = 6 + width(&duration);
        let mut add = |text: String, style| {
            let n = 3 + width(&text);
            if used + n <= room {
                spans.push(Span::styled(" · ", dim));
                spans.push(Span::styled(text, style));
                used += n;
            }
        };
        let total = u.input.saturating_add(u.output);
        if total > 0 {
            add(
                if narrow {
                    tokens(total)
                } else {
                    format!("{} tok", tokens(total))
                },
                dim,
            );
        }
        // The denominator is summed provider latency, not wall time spent waiting for tools.
        if u.output > 0 && model_secs > 0.0 {
            let rate = u.output as f64 / model_secs;
            add(
                if narrow {
                    format!("{rate:.0} t/s")
                } else {
                    format!("{rate:.1} tok/s")
                },
                accent,
            );
        }
        if let Some(cost) = u.cost() {
            add(cost, dim);
        }
        out.push(Line::from(spans));
        if !detailed {
            return;
        }
        // Break *between* fields; a continuation never starts or ends with a loose separator.
        let mut row = |parts: Vec<String>| {
            let available = room.saturating_sub(6);
            let mut line = String::new();
            for part in parts {
                if !line.is_empty() && width(&line) + 3 + width(&part) > available {
                    out.push(Line::styled(format!("      {line}"), dim));
                    line.clear();
                }
                if !line.is_empty() {
                    line.push_str(" · ");
                }
                line.push_str(&fit(&part, available));
            }
            out.push(Line::styled(format!("      {line}"), dim));
        };
        let mut counts = vec![
            self.time.clone(),
            format!("↑ {}", tokens(u.input)),
            format!("↓ {}", tokens(u.output)),
        ];
        if u.cached > 0 {
            counts.push(format!("cache {}", tokens(u.cached)));
        }
        if u.written > 0 {
            counts.push(format!("write {}", tokens(u.written)));
        }
        counts.extend(u.cache_hit());
        row(counts);
        let mut times = Vec::new();
        if let Some(ms) = self.ttft_ms {
            times.push(format!("TTFT {:.1}s", ms as f64 / 1000.0));
        }
        if model_secs > 0.0 {
            times.push(format!("model {model_secs:.1}s"));
        }
        for (n, name) in [(u.calls, "call"), (u.tools, "tool")] {
            times.push(format!("{n} {name}{}", if n == 1 { "" } else { "s" }));
        }
        row(times);
        if self.files > 0 {
            row(vec![
                format!("{} file{} changed", self.files, if self.files == 1 { "" } else { "s" }),
                format!("+{} -{}", self.added, self.deleted),
            ]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn receipt_counts_all_steps_but_not_the_previous_turn_or_shell_time() {
        let read = |value: Value| Usage::read(value.as_object().unwrap());
        let start = read(json!({"input_tokens": 100,"model_latency_s":5.2,"cost_usd":0.101,"model_calls":1}));
        let end = read(
            json!({"input_tokens":1100,"cached_tokens":850,"output_tokens":150,"model_latency_s":6.7,"cost_usd":0.104,"model_calls":3,"tool_calls":1}),
        );
        let mut r = Receipt::new(end.since(start), 8.0);
        r.changes(&[json!({"added":5,"deleted":3})]);
        let mut lines = Vec::new();
        r.render(90, true, &Palette::dark(), &mut lines);
        let text = lines.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
        for value in [
            "8.0s",
            "100.0 tok/s",
            "CH 85.0%",
            "2 calls",
            "1 tool",
            "1 file changed",
            "+5 -3",
        ] {
            assert!(text.contains(value), "{text}");
        }
        // The cost an older version saved is not taken for one.
        assert!(!text.contains('$'), "{text}");
    }

    #[test]
    fn a_receipt_shows_what_the_turn_cost_and_only_when_it_is_known() {
        let read = |value: Value| Usage::read(value.as_object().unwrap());
        let shown = |before: Value, after: Value| {
            let mut lines = Vec::new();
            let usage = read(after).since(read(before));
            Receipt::new(usage, 8.0).render(90, false, &Palette::dark(), &mut lines);
            lines[0].to_string()
        };
        let after = json!({"input_tokens": 900, "model_calls": 3, "spent_usd": 0.35});
        let turn = shown(json!({"model_calls": 1, "spent_usd": 0.1}), after.clone());
        assert!(turn.ends_with("900 tok · ≈$0.25"), "{turn}");
        // The first turn: nothing was spent before it.
        assert!(shown(json!({}), after.clone()).contains("≈$0.35"));
        // A model without a price, now or in an earlier turn.
        for (before, after) in [
            (
                json!({}),
                json!({"input_tokens": 9, "model_calls": 1, "spent_usd": null}),
            ),
            (json!({"model_calls": 1}), after),
        ] {
            assert!(!shown(before, after).contains('$'));
        }
    }
}
