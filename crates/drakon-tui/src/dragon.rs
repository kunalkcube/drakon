//! The dragon of the logo, looking over the message box: it climbs out from behind the box's top edge at the right,
//! and turns its head to look around and blinks, now and then while nothing happens and all the time while the model
//! works, when sparks rise between its horns too.
//!
//! It only ever stands on blank cells. As text needs the room it ducks at once, and comes back when the room has been
//! free for a moment, so it costs the conversation nothing. `"dragon": false` in the config sends it away.

use std::f64::consts::TAU;
use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::Frame;

use crate::brand::{bit, rows_at, TALL};
use crate::meter::ease;
use crate::style::Palette;

const WIDTH: usize = 20;
const ROWS: usize = 6;
/// Its size in dots: two to a cell across, four down.
const ACROSS: usize = WIDTH * 2;
const DOWN: usize = ROWS * 4;
/// Fewer rows than this show nothing that reads as horns.
const MIN_ROWS: usize = 3;
/// The narrowest terminal it comes out in, and the blank cells to its right.
const MIN_WIDTH: u16 = 50;
const MARGIN: u16 = 2;

const RISE: Duration = Duration::from_millis(450);
/// How long the room must have been free before it comes up.
const CALM: Duration = Duration::from_millis(400);

/// One look around, in seconds from its start: how far the head is turned, from -1 (left) to 1 (right). It looks at the
/// conversation, then the other way, then ahead.
const LOOK: [(f64, f64); 6] = [(0.0, 0.0), (0.5, -1.0), (2.2, -1.0), (3.1, 1.0), (4.8, 1.0), (5.3, 0.0)];
/// From one look to the next while the model works.
const WORKING: f64 = 6.4;
/// The same while nothing happens, and how far into such a round the look starts.
const IDLE: f64 = 14.0;
const PAUSE: f64 = 3.0;
/// When the eyes shut, on the clock of [`LOOK`], and for how long. The two before it starts are only seen when idle.
const BLINKS: [f64; 4] = [-2.1, -1.75, 2.6, 5.8];
const BLINK: f64 = 0.16;
/// How long the head takes to leave the pose it was in when the model starts or stops working.
const SETTLE: f64 = 0.4;
const SPARKS: u32 = 16;

/// The head from straight ahead, the logo's own pose, to turned 28 degrees to the right, 4 at a time; to the left it is
/// seen in a mirror. Drawn as [`crate::brand::MARK`] is, from `assets/brand/drakon.svg` down to below the eyes, the
/// snout standing in front of the brow and the horns behind it.
const POSES: [[&str; ROWS]; 8] = [
    [
        "                    ",
        "  ⠙⣦⣄          ⣠⣴⠋  ",
        "   ⠘⣿⣆        ⣰⣿⠃   ",
        "  ⢠ ⢻⣿⣆      ⣰⣿⡟ ⡄  ",
        "  ⠈⢷⣦⡙⣿⣿⣦⣶⣶⣴⣿⣿⢋⣴⡾⠁  ",
        "   ⠈⡻⣟⢿⣤⣝⣿⣿⣫⣤⡿⣻⢟⠁   ",
    ],
    [
        "                    ",
        "  ⠙⣦⣄          ⣠⡶⠃  ",
        "   ⠘⣿⣆        ⢰⣿⠃   ",
        "  ⢠⡀⠹⣿⣦⡀     ⣠⣿⡟ ⡀  ",
        "  ⠈⢿⣦⣜⣿⢿⣶⣲⣶⣢⣾⣿⣏⣤⣾⠃  ",
        "    ⡙⣟⠿⣦⣭⣿⣿⣟⣥⡾⢿⡟⡁   ",
    ],
    [
        "                    ",
        " ⠈⠳⣦⣄          ⣠⡾⠁  ",
        "   ⠘⣿⣦        ⢠⣿⠁   ",
        "  ⢠⡀⠘⣿⣷⣀     ⢀⣾⡿ ⡀  ",
        "   ⢿⣶⣌⢻⣿⣷⣴⣶⣆⣾⣿⡟⣥⣾⠃  ",
        "    ⡙⢿⡻⣷⣬⣻⣿⣿⣥⣼⢟⡟⡁   ",
    ],
    [
        "                    ",
        " ⠈⠳⣦⣄          ⣠⡞   ",
        "   ⠈⢿⣧        ⢠⣿⠁   ",
        "  ⠠⡀⠘⢿⣷⣄     ⢀⣼⣿ ⡀  ",
        "   ⢻⣶⣤⣻⣿⣿⣦⣶⣶⣴⣿⣿⣡⣾⠃  ",
        "    ⢉⢻⡛⢿⣤⣽⣿⣿⣫⣴⠟⡿⡁   ",
    ],
    [
        "                    ",
        " ⠈⠳⣦⣄          ⣰⠇   ",
        "   ⠈⢿⣷⡀       ⢠⣿    ",
        "   ⣄⠈⢻⣿⣦⡀     ⣼⣿ ⡄  ",
        "   ⠹⣷⣦⡝⣿⣿⣦⣲⣶⣲⣾⣿⣡⣾⠃  ",
        "    ⢈⠻⣟⠿⣦⣝⣿⣿⣯⣤⡿⡿⡃   ",
    ],
    [
        "                    ",
        " ⠈⠳⣦⣄          ⣼⠁   ",
        "   ⠈⢻⣷⡄       ⢐⣿    ",
        "   ⣄ ⠻⣿⣦⣀     ⣸⣿ ⡀  ",
        "   ⠘⣿⣦⣌⢿⣿⣷⣴⣶⣦⣾⣿⣣⣾⠁  ",
        "    ⠈⡙⣿⠻⣷⣬⣻⣿⣟⣥⡿⣻⡃   ",
    ],
    [
        "                    ",
        " ⠈⠓⢦⣄          ⡞    ",
        "    ⠻⣿⣄       ⠸⣧    ",
        "   ⢠⡀⠙⢿⣷⣄     ⣸⣿ ⡀  ",
        "   ⠈⢿⣶⣬⣻⣿⣷⣆⣶⣶⣾⣿⣣⣾   ",
        "     ⣙⢿⡻⢿⣬⣽⣿⣿⣥⡾⣻⡃   ",
    ],
    [
        "                    ",
        " ⠈⠓⢶⣄⡀        ⢠⡇    ",
        "    ⠙⣿⣦       ⠸⣇    ",
        "   ⠠⡀⠘⢿⣷⣤⡀    ⢰⣿    ",
        "    ⠻⣷⣤⡙⣿⣿⣦⣲⣶⣴⣿⣯⡾   ",
        "     ⢈⠻⣟⠿⣦⣝⣿⣿⣯⣼⢻⡃   ",
    ],
];

/// The bottom row of each pose with the eyes shut.
const SHUT: [&str; 8] = [
    "   ⠈⡻⣟⢿⣿⣿⣿⣿⣿⣿⡿⣻⢟⠁   ",
    "    ⡙⣟⠿⣿⣿⣿⣿⣿⣿⡿⢿⡟⡁   ",
    "    ⡙⢿⡻⣿⣿⣿⣿⣿⣿⣿⢟⡟⡁   ",
    "    ⢉⢻⡛⢿⣿⣿⣿⣿⣿⣿⠟⡿⡁   ",
    "    ⢈⠻⣟⠿⣿⣿⣿⣿⣿⣿⡿⡿⡃   ",
    "    ⠈⡙⣿⠻⣿⣿⣿⣿⣿⣿⡿⣻⡃   ",
    "     ⣙⢿⡻⢿⣿⣿⣿⣿⣿⡿⣻⡃   ",
    "     ⢈⠻⣟⠿⣿⣿⣿⣿⣿⣿⢻⡃   ",
];

/// A picture: a row of dots per entry, the leftmost in the lowest bit.
type Dots = [u64; DOWN];

/// Add a row of braille cells to a picture, from its dot row `top` down.
const fn decode(mut dots: Dots, cells: &str, top: usize) -> Dots {
    let bytes = cells.as_bytes();
    let (mut i, mut col) = (0, 0);
    while i < bytes.len() {
        if bytes[i] == b' ' {
            i += 1;
        } else {
            // UTF-8 encoding of U+2800..U+28FF: E2 [A0..A3] [80..BF].
            assert!(bytes[i] == 0xE2, "a space or a braille character");
            let cell = ((bytes[i + 1] & 0x03) << 6) | (bytes[i + 2] & 0x3F);
            let mut dot = 0;
            while dot < 8 {
                if cell & bit(dot % 2, dot / 2) != 0 {
                    dots[top + dot / 2] |= 1 << (col * 2 + dot % 2);
                }
                dot += 1;
            }
            i += 3;
        }
        col += 1;
    }
    assert!(col == WIDTH, "a row as wide as the drawing");
    dots
}

/// Every pose with its eyes open, and shut.
static HEADS: [[Dots; 2]; POSES.len()] = {
    let mut heads = [[[0; DOWN]; 2]; POSES.len()];
    let mut pose = 0;
    while pose < POSES.len() {
        let mut row = 0;
        while row < ROWS {
            heads[pose][0] = decode(heads[pose][0], POSES[pose][row], row * 4);
            let shut = if row == ROWS - 1 { SHUT[pose] } else { POSES[pose][row] };
            heads[pose][1] = decode(heads[pose][1], shut, row * 4);
            row += 1;
        }
        pose += 1;
    }
    heads
};

/// The head turned by `turn`, from -1 to 1.
fn head(turn: f64, shut: bool) -> Dots {
    let pose = (turn.abs() * (POSES.len() - 1) as f64).round() as usize;
    let dots = HEADS[pose][usize::from(shut)];
    if turn < 0.0 {
        dots.map(|row| row.reverse_bits() >> (u64::BITS as usize - ACROSS))
    } else {
        dots
    }
}

/// A number from 0 to 1 that looks random, always the same for the same `n`.
fn chance(n: u32) -> f64 {
    let n = n.wrapping_mul(2_654_435_761);
    f64::from((n ^ (n >> 15)).wrapping_mul(2_246_822_519)) / f64::from(u32::MAX)
}

/// The sparks at `t` seconds: most go out soon after they leave the brow, a few reach the tips of the horns.
fn sparks(t: f64, turn: f64) -> Dots {
    let mut dots = [0; DOWN];
    for spark in 0..SPARKS {
        let life = 0.8 + 0.6 * chance(spark);
        // Each has its own clock, and another way up every time it starts again.
        let clock = t / life + chance(spark + 50);
        let (again, age) = (clock as u32, clock.fract());
        let luck = |n: u32| chance(again.wrapping_mul(n) + spark);
        let reach = 5.0 + 13.0 * luck(31).powi(2);
        let x = ACROSS as f64 / 2.0 + 4.0 * turn + (luck(17) - 0.5) * 13.0 * (1.0 - 0.45 * age) + (age * TAU).sin();
        let y = 17.0 - age * reach;
        // Bright ones are two dots long.
        for y in [y, y + 1.0].into_iter().take(if age < 0.55 { 2 } else { 1 }) {
            if (0.0..DOWN as f64).contains(&y) && (0.0..ACROSS as f64).contains(&x) {
                dots[y as usize] |= 1 << x as usize;
            }
        }
    }
    dots
}

/// What stands above the box: the dragon, and the sparks around it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Picture {
    head: Dots,
    sparks: Dots,
}

pub struct Dragon {
    /// Its height above the box in dots: on its way from one to the other since `at`, which may be yet to come.
    from: f64,
    to: f64,
    at: Instant,
    /// When the model last started or stopped working, and how far the head was turned then.
    since: Instant,
    turned: f64,
    busy: bool,
    /// How many times as high as wide a cell is.
    tall: f64,
    /// What is on the screen.
    drawn: Picture,
}

impl Dragon {
    pub fn new(now: Instant) -> Self {
        Self {
            from: 0.0,
            to: 0.0,
            at: now,
            since: now,
            turned: 0.0,
            busy: false,
            tall: TALL,
            drawn: Picture {
                head: [0; DOWN],
                sparks: [0; DOWN],
            },
        }
    }

    fn height(&self, now: Instant) -> f64 {
        let t = now.saturating_duration_since(self.at).as_secs_f64() / RISE.as_secs_f64();
        self.from + (self.to - self.from) * ease(t)
    }

    /// Seconds since the model started or stopped working, and the same on the clock of [`LOOK`].
    fn clock(&self, now: Instant) -> (f64, f64) {
        let t = now.saturating_duration_since(self.since).as_secs_f64();
        (t, if self.busy { t % WORKING } else { t % IDLE - PAUSE })
    }

    /// How far the head is turned, from -1 (left) to 1 (right).
    fn turn(&self, now: Instant) -> f64 {
        let (t, clock) = self.clock(now);
        let look = LOOK
            .windows(2)
            .find(|pair| (pair[0].0..pair[1].0).contains(&clock))
            .map_or(0.0, |pair| {
                let ((start, from), (end, to)) = (pair[0], pair[1]);
                from + (to - from) * ease((clock - start) / (end - start))
            });
        (look + self.turned * (1.0 - ease(t / SETTLE))).clamp(-1.0, 1.0)
    }

    fn picture(&self, now: Instant) -> Picture {
        let (t, clock) = self.clock(now);
        let turn = self.turn(now);
        let shut = BLINKS.iter().any(|at| (*at..at + BLINK).contains(&clock));
        // It stands behind the box up to its height, and fewer rows of it are shown where they are further apart.
        let hidden = DOWN - (self.height(now).round() as usize).min(DOWN);
        let above = |dots: Dots| {
            let mut above = [0; DOWN];
            let rows = rows_at(DOWN, self.tall);
            for (y, from) in (hidden + DOWN - rows.len()..DOWN).zip(rows) {
                above[y] = dots[from];
            }
            above
        };
        Picture {
            head: above(head(turn, shut)),
            sparks: above(if self.busy { sparks(t, turn) } else { [0; DOWN] }),
        }
    }

    /// Whether the screen shows another picture than the one for `now`.
    pub fn due(&self, now: Instant) -> bool {
        self.picture(now) != self.drawn
    }

    /// Whether it is moving, and so wants to be looked at often.
    pub fn moving(&self, now: Instant) -> bool {
        let looking = (0.0..LOOK[LOOK.len() - 1].0).contains(&self.clock(now).1);
        self.to > 0.0 && (self.busy || looking || self.turn(now) != 0.0 || self.height(now) != self.to)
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

    /// Draw it on a finished screen, behind the top edge of the message box at row `edge`, for cells `tall` times as
    /// high as wide.
    pub fn draw(&mut self, frame: &mut Frame, edge: u16, palette: &Palette, tall: f64, busy: bool, now: Instant) {
        self.tall = tall;
        if busy != self.busy {
            self.turned = self.turn(now);
            self.since = now;
            self.busy = busy;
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
        for row in ROWS - rows..ROWS {
            for col in 0..WIDTH {
                let cell = |dots: &Dots| -> u8 {
                    (0..8)
                        .filter(|dot| dots[row * 4 + dot / 2] >> (col * 2 + dot % 2) & 1 == 1)
                        .map(|dot| bit(dot % 2, dot / 2))
                        .sum()
                };
                // A spark never shares a cell with the dragon, whose outline stays the logo's.
                let (dots, ink) = match cell(&self.drawn.head) {
                    0 => (cell(&self.drawn.sparks), palette.dim),
                    dots => (dots, palette.text),
                };
                if dots != 0 {
                    buffer[(left + col as u16, edge - (ROWS - row) as u16)]
                        .set_char(char::from_u32(0x2800 + u32::from(dots)).unwrap_or(' '))
                        .set_fg(ink.to_color());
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
                dragon.draw(frame, EDGE, &Palette::dark(), TALL, busy, now);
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

    /// The pose at rest as it stands at the right of an 80 column screen.
    fn stands_at_rest(rows: &[String]) -> bool {
        rows[EDGE as usize - ROWS..EDGE as usize]
            .iter()
            .zip(POSES[0])
            .all(|(row, art)| row.trim_end() == format!("{}{art}", " ".repeat(58)).trim_end())
    }

    #[test]
    fn ahead_it_is_symmetric_and_every_step_of_a_turn_is_another_picture() {
        for shut in [false, true] {
            let ahead = head(0.0, shut);
            assert_eq!(ahead.map(|row| row.reverse_bits() >> (64 - ACROSS)), ahead);
            let steps: Vec<Dots> = (-7..=7).map(|i| head(f64::from(i) / 7.0, shut)).collect();
            assert!(steps.windows(2).all(|pair| pair[0] != pair[1]));
        }
        for i in 0..=7 {
            let turn = f64::from(i) / 7.0;
            assert_ne!(head(turn, true), head(turn, false), "a blink shows at {turn}");
        }
    }

    #[test]
    fn it_climbs_out_of_the_box_blinks_looks_around_and_rests() {
        let start = Instant::now();
        let mut dragon = Dragon::new(start);
        assert_eq!(
            inked_rows(&screen(&mut dragon, 80, "", false, start)),
            0,
            "behind the box"
        );
        let half = inked_rows(&screen(&mut dragon, 80, "", false, at(start, 625)));
        assert!((1..ROWS).contains(&half), "on its way up: {half}");
        assert!(
            !stands_at_rest(&screen(&mut dragon, 80, "", false, at(start, 950))),
            "eyes shut"
        );
        assert!(stands_at_rest(&screen(&mut dragon, 80, "", false, at(start, 2000))));
        assert!(
            !dragon.due(at(start, 2100)) && !dragon.moving(at(start, 2100)),
            "resting costs nothing"
        );
        assert_eq!(dragon.turn(at(start, 4000)), -1.0, "towards the conversation");
        assert_eq!(dragon.turn(at(start, 7000)), 1.0);
        assert!(dragon.moving(at(start, 5500)));
        assert!(stands_at_rest(&screen(&mut dragon, 80, "", false, at(start, 10_000))));
        assert!(!dragon.moving(at(start, 10_000)));
    }

    #[test]
    fn where_cells_are_higher_it_stands_on_the_box_with_fewer_rows() {
        let start = Instant::now();
        let mut dragon = Dragon::new(start);
        screen(&mut dragon, 80, "", false, start);
        let rest = at(start, 2000);
        let whole = dragon.picture(rest).head;
        dragon.tall = 2.25;
        let head = dragon.picture(rest).head;
        let high = |dots: Dots| DOWN - dots.iter().position(|row| *row != 0).unwrap();
        assert_eq!(
            (high(whole), high(head)),
            (20, 18),
            "18 rows 2.25 / 2 as far apart are as high"
        );
        assert_eq!(head[DOWN - 1], whole[DOWN - 1], "still on the edge");
    }

    #[test]
    fn while_the_model_works_it_keeps_looking_and_sparks_rise_beside_it() {
        let start = Instant::now();
        let mut dragon = Dragon::new(start);
        screen(&mut dragon, 80, "", false, start);
        screen(&mut dragon, 80, "", true, at(start, 2000));
        let mut dim = 0;
        for ms in (2000..62_000).step_by(97) {
            let now = at(start, ms);
            screen(&mut dragon, 80, "", true, now);
            assert!(dragon.moving(now), "no rest while the model works");
            dim += usize::from(dragon.drawn.sparks != [0; DOWN]);
        }
        assert!(dim > 600, "sparks at nearly every moment: {dim}");
        // The moment it is over the sparks are gone, and the head goes back from where it was without a jump.
        let over = at(start, 2000 + 6400 * 9 + 1500);
        screen(&mut dragon, 80, "", true, over);
        let before = dragon.turn(over);
        assert_eq!(before, -1.0);
        screen(&mut dragon, 80, "", false, over);
        assert_eq!((dragon.turn(over), dragon.drawn.sparks), (before, [0; DOWN]));
        assert!(dragon.moving(at(over, 100)));
        assert!(stands_at_rest(&screen(&mut dragon, 80, "", false, at(over, 600))));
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
            (rows, dragon.height(at(start, ms)).round() as usize)
        };
        look(80, "", 0);
        assert_eq!(look(80, "", 5000).1, DOWN);
        // A line as wide as the screen with four rows under it: it ducks below it in the same frame.
        let (rows, height) = look(80, &above(4), 5001);
        assert_eq!((&rows[EDGE as usize - 5], height), (&line, 16));
        // With two rows under it, it goes, and it stays away until the room has been free for a moment.
        let (rows, height) = look(80, &above(2), 5002);
        assert_eq!((&rows[EDGE as usize - 3], height, inked_rows(&rows)), (&line, 0, 0));
        assert_eq!(look(80, "", 5100).1, 0);
        assert_eq!(look(80, "", 5300).1, 0);
        assert_eq!(look(80, "", 6100).1, DOWN);
        // Short lines leave it alone; a narrow terminal has no place for it.
        assert_eq!(look(80, &"short\n".repeat(9), 6200).1, DOWN);
        assert_eq!(look(49, "", 7200).1, 0);
    }
}
