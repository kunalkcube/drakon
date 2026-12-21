//! Opt-in progress communication; reminders ride existing model requests, never start their own.

use std::time::{Duration, Instant};

/// Appended to the system prompt when `progress_updates` is on.
pub const PROMPT: &str = r#"
## Progress updates
Before your first tool call, state in one sentence what you are about to do. While working, give short updates at
key moments: when you find something, change direction, or hit a blocker. Brief is good; silent is not. One sentence
per update is almost always enough. Use the person's language.
Share useful findings, decisions and next steps, not your internal deliberation. Group related operations into one
update rather than narrating each tool call. Do not invent progress or repeat an update when nothing has changed.
Before a lengthy operation, briefly say what you are doing and why. If work remains, include your update with the
next tool call in the same response: a reply without a tool call ends your turn. Finish with the result, not a promise
to keep working.
"#;

/// The note sent when the model has been silent for too long.
pub const REMINDER: &str =
    "[harness] The user hasn't heard from you in a while. As you continue, keep them updated when there's \
something to tell: a finding, a change of plan, or a blocker. One short sentence is enough; don't \
narrate internal deliberation or invent progress. If work remains, include the update with your next \
tool call in the same response.";

/// Silent replies (with no text) before a reminder may be sent.
pub const SILENT_RESPONSES: u32 = 5;
/// Seconds of silence before a reminder may be sent.
pub const SILENT_SECONDS: u64 = 60;
/// Most reminders in one user turn.
pub const MAX_REMINDERS: u32 = 3;

/// One user turn's silence budget. Tool output and reasoning are not user-facing progress reports.
#[derive(Debug)]
pub struct Reminder {
    since: Instant,
    silent: u32,
    /// How many reminders have been sent this turn.
    pub sent: u32,
}

impl Default for Reminder {
    fn default() -> Self {
        Self::new()
    }
}

impl Reminder {
    pub fn new() -> Self {
        Self {
            since: Instant::now(),
            silent: 0,
            sent: 0,
        }
    }

    /// Count a model reply: any text re-arms the budget, an empty one is silence.
    pub fn observe(&mut self, text: &str) {
        if text.trim().is_empty() {
            self.silent += 1;
        } else {
            self.since = Instant::now();
            self.silent = 0;
            self.sent = 0;
        }
    }

    /// The reminder to send now, if the budget says one is due.
    pub fn note(&mut self) -> Option<&'static str> {
        self.note_at(Instant::now())
    }

    /// `note()` against an explicit clock, so the time rule is testable.
    pub fn note_at(&mut self, now: Instant) -> Option<&'static str> {
        if self.silent == 0 || self.sent >= MAX_REMINDERS {
            return None;
        }
        if self.silent < SILENT_RESPONSES && now.duration_since(self.since) < Duration::from_secs(SILENT_SECONDS) {
            return None;
        }
        self.sent += 1;
        // Re-arm from this reminder, not from the original update, so time-based reminders cannot pile up.
        self.silent = 0;
        self.since = now;
        Some(REMINDER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_resets_and_silence_counts() {
        let mut r = Reminder::new();
        for _ in 0..SILENT_RESPONSES {
            r.observe("  ");
        }
        assert_eq!(r.note(), Some(REMINDER));
        r.observe("working on it");
        assert_eq!(r.sent, 0);
        assert_eq!(r.note(), None);
    }

    #[test]
    fn at_most_three_per_turn() {
        let mut r = Reminder::new();
        let mut now = Instant::now();
        let mut sent = 0;
        for _ in 0..10 {
            for _ in 0..SILENT_RESPONSES {
                r.observe("");
            }
            now += Duration::from_secs(1);
            if r.note_at(now).is_some() {
                sent += 1;
            }
        }
        assert_eq!(sent, MAX_REMINDERS);
    }

    #[test]
    fn time_alone_triggers_one_reminder() {
        let mut r = Reminder::new();
        let start = Instant::now();
        r.observe("");
        assert_eq!(r.note_at(start), None);
        assert_eq!(r.note_at(start + Duration::from_secs(SILENT_SECONDS)), Some(REMINDER));
    }
}
