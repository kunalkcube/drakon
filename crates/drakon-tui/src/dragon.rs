//! The dragon of the logo, looking over the message box: it climbs out from behind the box's top edge at the right and
//! waves its horns, for a moment now and then while nothing happens and all the time while the model works.
//!
//! It only ever stands on blank cells. As text needs the room it ducks at once, and comes back when the room has been
//! free for a moment, so it costs the conversation nothing. `"dragon": false` in the config sends it away.

use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::Frame;

use crate::style::Palette;

const WIDTH: usize = 20;
const ROWS: usize = 6;
/// Fewer rows than this show nothing that reads as horns.
const MIN_ROWS: usize = 3;
/// The narrowest terminal it comes out in, and the blank cells to its right.
const MIN_WIDTH: u16 = 50;
const MARGIN: u16 = 2;

const RISE: Duration = Duration::from_millis(450);
/// How long the room must have been free before it comes up.
const CALM: Duration = Duration::from_millis(400);
/// Seconds: one swing of the horns; the swings in a row and the whole round while nothing happens.
const SWING: f64 = 0.9;
const SWINGS: f64 = 3.0;
const ROUND: f64 = 8.0;

/// The horns from all the way out to all the way up, the logo's own pose in the middle. Drawn as [`crate::brand::MARK`]
/// is, from `assets/brand/drakon.svg` down to below the eyes, with each horn bent by 5 degrees more at its tip from one to the next.
const POSES: [[&str; ROWS]; 7] = [
    [
        "                    ",
        " ⣀⡀              ⢀⣀ ",
        "  ⠙⢿⣦⡀        ⢀⣴⡿⠋  ",
        "  ⢠⠈⢻⣷⣄      ⣠⣾⡟⠁⡄  ",
        "  ⠈⢷⣦⡙⣿⣿⣦⣶⣶⣴⣿⣿⢋⣴⡾⠁  ",
        "   ⠈⡻⣟⢿⣤⣝⣿⣿⣫⣤⡿⣻⢟⠁   ",
    ],
    [
        "                    ",
        " ⠤⣄⡀            ⢀⣠⠤ ",
        "  ⠈⢻⣷⡀        ⢀⣾⡟⠁  ",
        "  ⢠ ⢻⣿⣄      ⣠⣿⡟ ⡄  ",
        "  ⠈⢷⣦⡙⣿⣿⣦⣶⣶⣴⣿⣿⢋⣴⡾⠁  ",
        "   ⠈⡻⣟⢿⣤⣝⣿⣿⣫⣤⡿⣻⢟⠁   ",
    ],
    [
        "                    ",
        " ⠐⢦⣄⡀          ⢀⣠⡴⠂ ",
        "   ⠹⣿⡄        ⢠⣿⠏   ",
        "  ⢠ ⢻⣿⣄      ⣠⣿⡟ ⡄  ",
        "  ⠈⢷⣦⡙⣿⣿⣦⣶⣶⣴⣿⣿⢋⣴⡾⠁  ",
        "   ⠈⡻⣟⢿⣤⣝⣿⣿⣫⣤⡿⣻⢟⠁   ",
    ],
    [
        "                    ",
        "  ⠙⣦⣄          ⣠⣴⠋  ",
        "   ⠘⣿⣆        ⣰⣿⠃   ",
        "  ⢠ ⢻⣿⣆      ⣰⣿⡟ ⡄  ",
        "  ⠈⢷⣦⡙⣿⣿⣦⣶⣶⣴⣿⣿⢋⣴⡾⠁  ",
        "   ⠈⡻⣟⢿⣤⣝⣿⣿⣫⣤⡿⣻⢟⠁   ",
    ],
    [
        "  ⢀              ⡀  ",
        "   ⢻⣦          ⣴⡟   ",
        "    ⣿⣧        ⣼⣿    ",
        "  ⢠ ⠹⣿⣆      ⣰⣿⠏ ⡄  ",
        "  ⠈⢷⣦⡙⣿⣿⣦⣶⣶⣴⣿⣿⢋⣴⡾⠁  ",
        "   ⠈⡻⣟⢿⣤⣝⣿⣿⣫⣤⡿⣻⢟⠁   ",
    ],
    [
        "   ⢄            ⡠   ",
        "   ⠘⣷⡄        ⢠⣾⠃   ",
        "    ⢹⣷        ⣾⡏    ",
        "  ⢠ ⠸⣿⣦      ⣴⣿⠇ ⡄  ",
        "  ⠈⢷⣦⡙⣿⣿⣦⣶⣶⣴⣿⣿⢋⣴⡾⠁  ",
        "   ⠈⡻⣟⢿⣤⣝⣿⣿⣫⣤⡿⣻⢟⠁   ",
    ],
    [
        "    ⣄          ⣠    ",
        "    ⢿⣆        ⣰⡿    ",
        "    ⢸⣿        ⣿⡇    ",
        "  ⢠ ⠸⣿⣧      ⣼⣿⠇ ⡄  ",
        "  ⠈⢷⣦⡙⣿⣿⣦⣶⣶⣴⣿⣿⢋⣴⡾⠁  ",
        "   ⠈⡻⣟⢿⣤⣝⣿⣿⣫⣤⡿⣻⢟⠁   ",
    ],
];
const REST: usize = POSES.len() / 2;

/// Pre-decoded braille bitmasks for O(1) dot lookup during animation frames.
const fn decode_poses() -> [[[u8; WIDTH]; ROWS]; 7] {
    let mut table = [[[0u8; WIDTH]; ROWS]; 7];
    let mut p = 0;
    while p < 7 {
        let mut r = 0;
        while r < ROWS {
            let bytes = POSES[p][r].as_bytes();
            let mut i = 0;
            let mut col = 0;
            while i < bytes.len() && col < WIDTH {
                if bytes[i] == b' ' {
                    table[p][r][col] = 0;
                    i += 1;
                } else if i + 2 < bytes.len() && bytes[i] == 0xE2 {
                    // UTF-8 encoding of U+2800..U+28FF: E2 [A0..A3] [80..BF].
                    table[p][r][col] = ((bytes[i + 1] & 0x03) << 6) | (bytes[i + 2] & 0x3F);
                    i += 3;
                } else {
                    panic!("expected ASCII space or braille character in POSES");
                }
                col += 1;
            }
            r += 1;
        }
        p += 1;
    }
    table
}

const POSE_BITS: [[[u8; WIDTH]; ROWS]; 7] = decode_poses();

/// Whether the dot at (`x`, `y`) of a pose is inked: two to a cell across, four down.
fn inked(pose: usize, x: usize, y: usize) -> bool {
    (POSE_BITS[pose][y / 4][x / 2] as u32) & bit(x % 2, y % 4) != 0
}

/// The bit of a braille cell's dot.
fn bit(x: usize, y: usize) -> u32 {
    [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]][y][x]
}

pub struct Dragon {
    /// Its height above the box in dots: on its way from one to the other since `at`, which may be yet to come.
    from: f64,
    to: f64,
    at: Instant,
    /// When this round of waving began.
    round: Instant,
    busy: bool,
    /// The pose and the height on the screen.
    drawn: (usize, usize),
}

impl Dragon {
    pub fn new(now: Instant) -> Self {
        Self {
            from: 0.0,
            to: 0.0,
            at: now,
            round: now,
            busy: false,
            drawn: (REST, 0),
        }
    }

    fn height(&self, now: Instant) -> f64 {
        let t = now.saturating_duration_since(self.at).as_secs_f64() / RISE.as_secs_f64();
        self.from + (self.to - self.from) * crate::meter::ease(t)
    }

    /// Seconds into the waving, or None between two rounds of it.
    fn waving(&self, now: Instant) -> Option<f64> {
        let t = now.saturating_duration_since(self.round).as_secs_f64();
        let t = if self.busy { t } else { t % ROUND };
        (self.busy || t < SWING * SWINGS).then_some(t)
    }

    fn picture(&self, now: Instant) -> (usize, usize) {
        let height = self.height(now).round() as usize;
        let swing = self
            .waving(now)
            .map_or(0.0, |t| (t / SWING * std::f64::consts::TAU).sin());
        // Out of sight every pose is the same picture.
        let pose = if height == 0 {
            REST
        } else {
            (REST as f64 * (1.0 + swing)).round() as usize
        };
        (pose, height)
    }

    /// Whether the screen shows another picture than the one for `now`.
    pub fn due(&self, now: Instant) -> bool {
        self.picture(now) != self.drawn
    }

    /// Whether it is moving, and so wants to be looked at often.
    pub fn moving(&self, now: Instant) -> bool {
        self.to > 0.0 && (self.waving(now).is_some() || self.height(now) != self.to)
    }

    /// Take the blank rows there are above the box: duck at once when they are fewer, rise after a calm moment.
    fn make_room(&mut self, rows: usize, now: Instant) {
        let room = if rows < MIN_ROWS {
            0.0
        } else {
            (rows.min(ROWS) * 4) as f64
        };
        if room == self.to {
            return;
        }
        self.from = self.height(now).min(room);
        self.to = room;
        self.at = now + CALM;
    }

    /// Draw it on a finished screen, behind the top edge of the message box at row `edge`.
    pub fn draw(&mut self, frame: &mut Frame, edge: u16, palette: &Palette, busy: bool, now: Instant) {
        if busy != self.busy {
            self.busy = busy;
            self.round = now;
        }
        let area = frame.area();
        let width = WIDTH as u16;
        let left = area.right().saturating_sub(width + MARGIN);
        let buffer = frame.buffer_mut();
        let blank = |y: u16| {
            // One more cell on the left keeps it off the end of a line.
            Rect::new(left - 1, y, width + 1, 1)
                .positions()
                .all(|at| buffer[at].symbol() == " " && buffer[at].bg == Color::Reset)
        };
        let rows = if area.width < MIN_WIDTH {
            0
        } else {
            (area.top()..edge).rev().take(ROWS).take_while(|y| blank(*y)).count()
        };
        self.make_room(rows, now);
        self.drawn = self.picture(now);
        let (pose, height) = self.drawn;
        for row in 0..height.div_ceil(4) {
            for col in 0..WIDTH {
                // The dots of this cell, counted from the top of the drawing, which stands `height` above the edge.
                let dots: u32 = (0..8)
                    .map(|i| (i % 2, i / 2))
                    .filter(|(x, y)| {
                        (height + y)
                            .checked_sub((row + 1) * 4)
                            .is_some_and(|y| inked(pose, col * 2 + x, y))
                    })
                    .map(|(x, y)| bit(x, y))
                    .sum();
                if let Some(ch) = char::from_u32(0x2800 + dots).filter(|_| dots != 0) {
                    buffer[(left + col as u16, edge - 1 - row as u16)]
                        .set_char(ch)
                        .set_fg(palette.text.to_color());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, widgets::Paragraph, Terminal};

    const EDGE: u16 = 10;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    /// The rows above the box with `text` on the screen and the dragon over it.
    fn screen(dragon: &mut Dragon, width: u16, text: &str, busy: bool, now: Instant) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, EDGE + 3)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(Paragraph::new(text.to_string()), frame.area());
                dragon.draw(frame, EDGE, &Palette::dark(), busy, now);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..EDGE + 3)
            .map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect()
    }

    fn inked_rows(rows: &[String]) -> usize {
        rows.iter()
            .filter(|row| row.chars().any(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch)))
            .count()
    }

    #[test]
    fn every_pose_is_symmetric_and_differs_from_the_next() {
        for (i, pose) in POSES.iter().enumerate() {
            assert!(pose.iter().all(|row| row.chars().count() == WIDTH), "{pose:?}");
            for y in 0..ROWS * 4 {
                for x in 0..WIDTH {
                    assert_eq!(inked(i, x, y), inked(i, WIDTH * 2 - 1 - x, y), "pose {i} at {x},{y}");
                }
            }
        }
        assert!(POSES.windows(2).all(|pair| pair[0] != pair[1]));
    }

    #[test]
    fn it_climbs_out_of_the_box_and_waves_then_rests() {
        let start = Instant::now();
        let mut dragon = Dragon::new(start);
        assert_eq!(
            inked_rows(&screen(&mut dragon, 80, "", false, start)),
            0,
            "behind the box"
        );
        let half = inked_rows(&screen(&mut dragon, 80, "", false, at(start, 625)));
        assert!((1..ROWS).contains(&half), "on its way up: {half}");
        // At rest it is the drawing, whole, standing on the edge of the box at the right.
        let rest = screen(&mut dragon, 80, "", false, at(start, 5000));
        for (row, art) in rest[EDGE as usize - ROWS..].iter().zip(POSES[REST]) {
            assert_eq!(row.trim_end(), format!("{}{art}", " ".repeat(58)).trim_end());
        }
        assert!(
            !dragon.due(at(start, 5100)) && !dragon.moving(at(start, 5100)),
            "resting costs nothing"
        );
        // Within one swing the horns go all the way out and all the way up, idle or not.
        for busy in [false, true] {
            let round = at(start, 8000);
            screen(&mut dragon, 80, "", busy, round);
            let seen: std::collections::BTreeSet<usize> =
                (0..30).map(|i| dragon.picture(at(round, i * 30)).0).collect();
            assert_eq!(seen.len(), POSES.len(), "busy {busy}: {seen:?}");
            assert!(dragon.moving(at(round, 300)));
        }
        assert!(dragon.moving(at(start, 8000 + 60_000)), "no rest while the model works");
    }

    #[test]
    fn it_never_stands_on_text() {
        let start = Instant::now();
        let mut dragon = Dragon::new(start);
        let line = "x".repeat(80);
        let above = |rows: usize| format!("{}{line}", "\n".repeat(EDGE as usize - rows - 1));
        // What is on the screen, and how many dots of the dragon stand above the box.
        let mut look = |width: u16, text: &str, ms: u64| {
            let rows = screen(&mut dragon, width, text, false, at(start, ms));
            (rows, dragon.drawn.1)
        };
        look(80, "", 0);
        assert_eq!(look(80, "", 5000).1, ROWS * 4);
        // A line as wide as the screen with four rows under it: it ducks below it in the same frame.
        let (rows, height) = look(80, &above(4), 5001);
        assert_eq!((&rows[EDGE as usize - 5], height), (&line, 16));
        // With two rows under it, it goes, and it stays away until the room has been free for a moment.
        let (rows, height) = look(80, &above(2), 5002);
        assert_eq!((&rows[EDGE as usize - 3], height, inked_rows(&rows)), (&line, 0, 0));
        assert_eq!(look(80, "", 5100).1, 0);
        assert_eq!(look(80, "", 5300).1, 0);
        assert_eq!(look(80, "", 6100).1, ROWS * 4);
        // Short lines leave it alone; a narrow terminal has no place for it.
        assert_eq!(look(80, &"short\n".repeat(9), 6200).1, ROWS * 4);
        assert_eq!(look(49, "", 7200).1, 0);
    }
}
