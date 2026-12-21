//! One terminal reader. Crossterm 0.28's Unix reader cannot expose OSC 11 or
//! DEC 2031 reports. Keep the appearance negotiation on the same byte stream
//! and use Termina's incremental VT decoder for everything else.
use crate::terminal_theme::Report;
pub use crossterm::event::{Event, MouseButton, MouseEventKind};
use std::{io, time::Duration};

#[derive(Default)]
pub struct Batch {
    pub events: Vec<Event>,
    pub reports: Vec<Report>,
}

#[derive(Default)]
pub struct TerminalInput {
    #[cfg(unix)]
    decoder: termina::Parser,
    #[cfg(unix)]
    colors: crate::terminal_theme::ColorParser,
    #[cfg(unix)]
    pending: Vec<u8>,
}

#[cfg(not(unix))]
impl TerminalInput {
    pub fn read(&mut self, wait: Duration) -> io::Result<Option<Batch>> {
        let mut batch = Batch::default();
        if crossterm::event::poll(wait)? {
            batch.events.push(crossterm::event::read()?);
        }
        Ok(Some(batch))
    }
}

#[cfg(unix)]
impl TerminalInput {
    /// No detached stdin thread: when we hand the TTY to $EDITOR there is
    /// no competing reader. A short timeout only resolves a *lone* Escape (or
    /// legacy `ESC P`), never mid-CSI or mid-bracketed-paste.
    pub fn read(&mut self, wait: Duration) -> io::Result<Option<Batch>> {
        use nix::poll::{poll, PollFd, PollFlags};
        use std::os::fd::{AsFd, AsRawFd};
        let stdin = io::stdin();
        let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
        let waiting_for_esc =
            !self.colors.in_bracketed_paste() && (self.pending == [27] || self.colors.has_pending_esc());
        let timeout: u16 = if waiting_for_esc {
            28
        } else {
            wait.as_millis().min(u16::MAX as u128) as u16
        };
        match poll(&mut fds, timeout) {
            Ok(0) => Ok(Some(self.feed(&[]))),
            Err(nix::errno::Errno::EINTR) => Ok(Some(Batch::default())),
            Err(e) => Err(e.into()),
            Ok(_) => {
                let mut buf = [0; 8192];
                match nix::unistd::read(stdin.as_raw_fd(), &mut buf) {
                    Ok(0) => Ok(None),
                    Ok(n) => Ok(Some(self.feed(&buf[..n]))),
                    Err(nix::errno::Errno::EINTR) => Ok(Some(Batch::default())),
                    Err(e) => Err(e.into()),
                }
            }
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Batch {
        let timeout = bytes.is_empty();
        self.pending.extend_from_slice(bytes);

        // Decode only complete UTF-8. When new bytes arrived outside a bracketed paste,
        // hold back a trailing ESC for the next read: it could introduce an appearance
        // report, an Alt chord, CSI, or a paste delimiter.
        let mut end = self.pending.len();
        if !timeout && !self.colors.in_bracketed_paste() && self.pending.last() == Some(&27) {
            end -= 1;
        }
        if let Err(e) = std::str::from_utf8(&self.pending[..end]) {
            if e.error_len().is_none() {
                end = e.valid_up_to();
            }
        }

        let (reports, mut keys) = if end > 0 {
            let chunk = String::from_utf8_lossy(&self.pending[..end]).into_owned();
            self.pending.drain(..end);
            self.colors.feed(&chunk)
        } else {
            (Vec::new(), String::new())
        };

        if timeout && !self.colors.in_bracketed_paste() {
            let flushed = self.colors.flush();
            if !flushed.is_empty() {
                keys.push_str(&flushed);
            }
        }

        if !keys.is_empty() {
            if self.colors.in_bracketed_paste() {
                self.decoder.parse(keys.as_bytes(), true);
            } else {
                // Keep split CSI and bracketed paste sequences buffered (`more = true`).
                // Only flush an explicit back-to-back `\x1b\x1b` double-Escape if it arrived
                // together in one read.
                let bytes = keys.as_bytes();
                let mut start = 0;
                for i in 0..bytes.len().saturating_sub(1) {
                    if bytes[i] == 0x1b && bytes[i + 1] == 0x1b {
                        self.decoder.parse(&bytes[start..=i], true);
                        self.decoder.parse(&[], false);
                        start = i + 1;
                    }
                }
                if start < bytes.len() {
                    self.decoder.parse(&bytes[start..], true);
                }
                if keys.ends_with('\x1b') && self.pending == [27] {
                    self.decoder.parse(&[], false);
                }
            }
        }

        // Only tell Termina there are no more bytes when a read timeout expired and we are
        // neither inside a bracketed paste nor waiting on a split appearance report.
        if timeout && self.pending.is_empty() && !self.colors.in_bracketed_paste() && !self.colors.has_pending_report()
        {
            self.decoder.parse(&[], false);
        }

        let events = std::iter::from_fn(|| self.decoder.pop())
            .filter_map(translate)
            .collect();
        Batch { events, reports }
    }
}

#[cfg(unix)]
fn translate_modifiers(raw: termina::event::Modifiers) -> crossterm::event::KeyModifiers {
    use crossterm::event::KeyModifiers;
    use termina::event::Modifiers as V;
    // Both use the Kitty protocol modifier bit order, except that
    // Crossterm stores Control and Alt in the opposite order.
    let mut modifiers = KeyModifiers::empty();
    for (from, to) in [
        (V::SHIFT, KeyModifiers::SHIFT),
        (V::CONTROL, KeyModifiers::CONTROL),
        (V::ALT, KeyModifiers::ALT),
        (V::SUPER, KeyModifiers::SUPER),
        (V::META, KeyModifiers::META),
        (V::HYPER, KeyModifiers::HYPER),
    ] {
        modifiers.set(to, raw.contains(from));
    }
    modifiers
}

#[cfg(unix)]
fn translate(event: termina::event::Event) -> Option<Event> {
    use crossterm::event::{KeyCode as C, KeyEvent, MouseButton, MouseEvent, MouseEventKind as M};
    use termina::event::{Event as Vt, KeyCode as K, KeyEventKind, MouseButton::Left, MouseEventKind as Mouse};
    Some(match event {
        Vt::Key(key) if key.kind != KeyEventKind::Release => {
            let code = match key.code {
                K::Char(c) => C::Char(c),
                K::Enter => C::Enter,
                K::Backspace => C::Backspace,
                K::Delete => C::Delete,
                K::Tab => C::Tab,
                K::BackTab => C::BackTab,
                K::Escape => C::Esc,
                K::Left => C::Left,
                K::Right => C::Right,
                K::Up => C::Up,
                K::Down => C::Down,
                K::Home => C::Home,
                K::End => C::End,
                K::PageUp => C::PageUp,
                K::PageDown => C::PageDown,
                K::Function(n) => C::F(n),
                _ => return None,
            };
            Event::Key(KeyEvent::new(code, translate_modifiers(key.modifiers)))
        }
        Vt::Paste(text) => Event::Paste(text),
        Vt::Mouse(mouse) => Event::Mouse(MouseEvent {
            kind: match mouse.kind {
                Mouse::ScrollUp => M::ScrollUp,
                Mouse::ScrollDown => M::ScrollDown,
                Mouse::Down(Left) => M::Down(MouseButton::Left),
                Mouse::Up(Left) => M::Up(MouseButton::Left),
                Mouse::Drag(Left) => M::Drag(MouseButton::Left),
                _ => return None,
            },
            column: mouse.column,
            row: mouse.row,
            modifiers: translate_modifiers(mouse.modifiers),
        }),
        _ => return None,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::style::Theme;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn split_csi_sequences_survive_chunk_boundaries() {
        let mut input = TerminalInput::default();
        // Shift+Enter CSI-u split right after `ESC [`
        let first = input.feed(b"\x1b[");
        assert!(first.events.is_empty(), "incomplete CSI must stay buffered");
        let second = input.feed(b"13;2u");
        assert_eq!(
            second.events,
            vec![Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT))]
        );

        // Ctrl+Right split mid-parameter
        assert!(input.feed(b"\x1b[1;").events.is_empty());
        let done = input.feed(b"5C");
        assert_eq!(
            done.events,
            vec![Event::Key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL))]
        );
    }

    #[test]
    fn multi_chunk_bracketed_paste_and_embedded_escapes_stay_intact() {
        let mut input = TerminalInput::default();
        let part1 = b"\x1b[200~hello ";
        let part2 = b"\x1b[31mred\x1b[0m ";
        let part3 = b"world\x1b[201~";
        assert!(input.feed(part1).events.is_empty());
        // Even an idle timeout while pasting must not prematurely close the paste.
        assert!(input.feed(&[]).events.is_empty());
        assert!(input.feed(part2).events.is_empty());
        let done = input.feed(part3);
        assert_eq!(
            done.events,
            vec![Event::Paste("hello \x1b[31mred\x1b[0m world".to_string())]
        );
    }

    #[test]
    fn lone_escape_resolves_on_timeout_while_split_alt_chord_combines() {
        let mut input = TerminalInput::default();
        assert!(input.feed(b"\x1b").events.is_empty());
        let timed_out = input.feed(&[]);
        assert_eq!(
            timed_out.events,
            vec![Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))]
        );

        // Split Alt+P across two reads
        assert!(input.feed(b"\x1b").events.is_empty());
        let chord = input.feed(b"p");
        assert_eq!(
            chord.events,
            vec![Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::ALT))]
        );

        // Double Escape delivered in one read
        let first = input.feed(b"\x1b\x1b");
        let second = input.feed(&[]);
        let combined: Vec<Event> = first.events.into_iter().chain(second.events).collect();
        assert_eq!(
            combined,
            vec![
                Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
                Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            ]
        );
    }

    #[test]
    fn split_utf8_and_osc_reports_and_mouse_modifiers_decode_cleanly() {
        let mut input = TerminalInput::default();
        // '€' = E2 82 AC split across reads
        assert!(input.feed(&[0xe2]).events.is_empty());
        let batch = input.feed(&[0x82, 0xac]);
        assert_eq!(
            batch.events,
            vec![Event::Key(KeyEvent::new(KeyCode::Char('€'), KeyModifiers::NONE))]
        );

        // OSC 11 split across reads
        assert!(input.feed(b"\x1b]11;rgb:ffff/ff").reports.is_empty());
        let report_batch = input.feed(b"ff/ffff\x07");
        assert_eq!(report_batch.reports, vec![Report::Background(Some(Theme::Light))]);

        // SGR mouse press with Shift (4) + Control (16) = button 20 at col 5, row 3 (1-based -> 4, 2)
        let mouse_batch = input.feed(b"\x1b[<20;5;3M");
        assert_eq!(mouse_batch.events.len(), 1);
        match &mouse_batch.events[0] {
            Event::Mouse(m) => {
                assert_eq!(m.kind, MouseEventKind::Down(MouseButton::Left));
                assert_eq!((m.column, m.row), (4, 2));
                assert!(m.modifiers.contains(KeyModifiers::SHIFT));
                assert!(m.modifiers.contains(KeyModifiers::CONTROL));
            }
            other => panic!("expected mouse event, got {other:?}"),
        }
    }
}
