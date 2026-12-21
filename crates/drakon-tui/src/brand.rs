//! Drakon's welcome: the logo in braille, in the ink of the palette, with the session beside it.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::style::Palette;

pub const NAME: &str = "Drakon";
pub const SLOGAN: &str = "Give the model full rein!";
/// The mark's width in cells: every row is padded to it.
pub const WIDTH: usize = 24;

/// The filled shape of `assets/brand/drakon.svg`, one terminal row per entry: cropped to the shape, its two halves
/// averaged so the face is symmetric, and sampled at the 2x4 dots of each braille cell. A dot is set where half of its
/// area is filled, or 56% from the brow down, which keeps the thin gaps (eyes, nostrils, mouth, fangs) open. The gaps
/// are left to the terminal's own background.
pub const MARK: [&str; 12] = [
    "⠐⢶⣄⡀                ⢀⣠⡶⠂",
    "  ⠹⣿⣦              ⣴⣿⠏  ",
    "   ⢻⣿⣧            ⣼⣿⡟   ",
    "   ⠘⣿⣿⣦          ⣴⣿⣿⠃   ",
    " ⢸⣦⡀⠙⢿⣿⣷⣄      ⣠⣾⣿⡿⠋⢀⣴⡇ ",
    "  ⢻⣿⣶⣌⢿⡿⣿⣿⣜⣿⣿⣣⣿⣿⢿⡿⣡⣶⣿⡟  ",
    "   ⠙⢿⡟⢿⣷⣄⣙⢿⣿⣿⡿⣋⣠⣾⡿⢻⡿⠋   ",
    "   ⠐⢶⣿⣦⡉⡛⣿⡿⣿⣿⢿⣿⢛⢉⣴⣿⡶⠂   ",
    "     ⠉⠛⢷⡜⣌⠻⢛⡛⠟⣡⢣⡾⠛⠉     ",
    "        ⢳⡸⣼⣿⣿⣧⢇⡞        ",
    "        ⠈⣇⠟⠿⠿⠻⣸⠁        ",
    "         ⠹⡶⠶⠶⢶⠏         ",
];

/// How many times as high as wide the cells are that the drawings are made for, and that most terminals have.
pub const TALL: f64 = 2.0;

/// The rows to show of a drawing `rows` dots high where a cell is `tall` times as high as wide. Higher cells than the
/// drawings are made for would stretch them, so some rows are left out, evenly.
pub(crate) fn rows_at(rows: usize, tall: f64) -> impl ExactSizeIterator<Item = usize> {
    let shown = (rows as f64 * TALL / tall.clamp(TALL, 3.0)).round() as usize;
    (0..shown).map(move |row| (2 * row + 1) * rows / (2 * shown))
}

/// The bit of a braille cell's dot.
pub(crate) const fn bit(x: usize, y: usize) -> u8 {
    [[0x01, 0x08], [0x02, 0x10], [0x04, 0x20], [0x40, 0x80]][y][x]
}

/// [`MARK`] for cells `tall` times as high as wide.
fn mark(tall: f64) -> Vec<String> {
    let cells = MARK.map(|row| {
        row.chars()
            .map(|ch| (ch as u32).saturating_sub(0x2800) as u8)
            .collect::<Vec<_>>()
    });
    let shown: Vec<usize> = rows_at(MARK.len() * 4, tall).collect();
    shown
        .chunks(4)
        .map(|rows| {
            (0..WIDTH)
                .map(|col| {
                    let dots: u8 = (0..2)
                        .flat_map(|x| rows.iter().enumerate().map(move |(y, from)| (x, y, *from)))
                        .filter(|(x, _, from)| cells[from / 4][col] & bit(*x, from % 4) != 0)
                        .map(|(x, y, _)| bit(x, y))
                        .sum();
                    match dots {
                        0 => ' ',
                        dots => char::from_u32(0x2800 + u32::from(dots)).unwrap_or(' '),
                    }
                })
                .collect()
        })
        .collect()
}

/// Whether a terminal of this size has room for the mark with the text beside it and the composer below. The text
/// stands alone in a smaller one.
pub fn fits(width: usize, height: usize) -> bool {
    width >= WIDTH + 24 && height >= MARK.len() + 4
}

/// The welcome tagline in subdued text.
pub fn slogan(p: &Palette) -> Line<'static> {
    Line::from(Span::styled(
        SLOGAN,
        Style::default().fg(p.dim.to_color()).add_modifier(Modifier::ITALIC),
    ))
}

/// The name and the version beside it.
pub fn head(version: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(NAME, Style::default().add_modifier(Modifier::BOLD)),
        Span::styled("  ", Style::default().add_modifier(Modifier::DIM)),
        Span::styled(format!("v{version}"), Style::default().add_modifier(Modifier::DIM)),
    ])
}

/// The welcome, a line per row: the mark with the name, the slogan and `lines` (what this session is) beside it,
/// halfway down, for cells `tall` times as high as wide. Without `drawn` (see [`fits`]) the same text stands alone.
pub fn banner(p: &Palette, version: &str, lines: Vec<Line<'static>>, drawn: bool, tall: f64) -> Vec<Line<'static>> {
    let mut beside = vec![head(version), slogan(p), Line::default()];
    beside.extend(lines);
    if !drawn {
        return beside.into_iter().map(|row| prefix(row, "  ")).collect();
    }
    let mark = mark(tall);
    let top = mark.len().saturating_sub(beside.len()) / 2;
    let ink = p.fg(p.text);
    mark.into_iter()
        .enumerate()
        .map(|(i, art)| {
            let mut line = Line::from(vec![Span::raw("  "), Span::styled(art, ink)]);
            if let Some(row) = i.checked_sub(top).and_then(|i| beside.get(i)) {
                if row.width() > 0 {
                    line.spans.push(Span::raw("   "));
                    line.spans.extend(styled(row));
                }
            }
            line
        })
        .collect()
}

fn prefix(line: Line<'static>, text: &str) -> Line<'static> {
    let mut out = Line::from(Span::raw(text.to_string()));
    out.spans.extend(styled(&line));
    out
}

/// A line's spans with its own style under theirs, so that it survives their move into another line.
fn styled(line: &Line<'static>) -> Vec<Span<'static>> {
    line.spans
        .iter()
        .map(|span| Span::styled(span.content.clone(), line.style.patch(span.style)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::{width, Palette};

    fn plain(line: &Line<'static>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn the_mark_is_a_padded_symmetric_braille_drawing() {
        // A braille cell seen in a mirror: its two dot columns change places.
        let mirror = |ch: char| {
            if ch == ' ' {
                return ch;
            }
            let dots = ch as u32 - 0x2800;
            let swapped = (dots & 0x07) << 3 | (dots & 0x38) >> 3 | (dots & 0x40) << 1 | (dots & 0x80) >> 1;
            char::from_u32(0x2800 + swapped).unwrap()
        };
        assert_eq!(WIDTH, MARK.len() * 2, "cells are twice as tall as wide");
        for row in MARK {
            assert_eq!(width(row), WIDTH, "{row:?}");
            assert!(row
                .chars()
                .all(|ch| ch == ' ' || ('\u{2801}'..='\u{28ff}').contains(&ch)));
            assert_eq!(row.chars().rev().map(mirror).collect::<String>(), row);
        }
    }

    #[test]
    fn the_mark_keeps_its_shape_where_cells_are_higher() {
        assert_eq!(mark(TALL), MARK, "untouched where it was made for");
        assert_eq!(mark(1.7), MARK, "and where cells are lower");
        // Ptyxis with Fira Code has cells of 8x18 pixels, Adwaita Mono's are 8x21.
        for (tall, rows) in [(2.25, 11), (2.625, 10), (9.0, 8)] {
            let drawn = mark(tall);
            assert_eq!(drawn.len(), rows, "{tall}");
            assert!(drawn.iter().all(|row| width(row) == WIDTH));
            let high = rows_at(MARK.len() * 4, tall).len() as f64 * tall.min(3.0) / TALL;
            assert!((high - 48.0).abs() <= 1.5, "as high as ever: {high}");
        }
    }

    #[test]
    fn the_mark_is_drawn_only_where_it_fits() {
        assert!(fits(80, 24), "the classic terminal");
        assert!(fits(48, 16));
        assert!(!fits(47, 40));
        assert!(!fits(120, 15));
    }

    #[test]
    fn the_slogan_is_slanted_grey_text() {
        let p = Palette::dark();
        let line = slogan(&p);
        assert_eq!(plain(&line), "Give the model full rein!");
        assert_eq!(line.spans[0].style.fg, Some(p.dim.to_color()));
        assert!(line.spans[0].style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn the_banner_puts_the_session_beside_the_mark() {
        for p in [Palette::dark(), Palette::light()] {
            let lines = vec![Line::from("cwd /tmp"), Line::styled("model gpt", p.fg(p.dim))];
            let rows = banner(&p, "0.1.0", lines, true, TALL);
            assert_eq!(rows.len(), MARK.len(), "as tall as the mark");
            for (row, art) in rows.iter().zip(MARK) {
                assert!(plain(row).starts_with(&format!("  {art}")), "{row:?}");
                assert_eq!(row.spans[1].style.fg, Some(p.text.to_color()), "one ink");
            }
            let beside: Vec<String> = rows
                .iter()
                .map(|row| plain(row).chars().skip(2 + WIDTH).collect())
                .collect();
            assert_eq!(
                beside[3..8],
                [
                    "   Drakon  v0.1.0",
                    "   Give the model full rein!",
                    "",
                    "   cwd /tmp",
                    "   model gpt"
                ]
            );
            let model = rows[7].spans.last().unwrap();
            assert_eq!(model.style.fg, Some(p.dim.to_color()), "a line keeps its own style");
            assert!(
                beside[..3].iter().chain(&beside[8..]).all(String::is_empty),
                "{beside:?}"
            );
        }
    }

    #[test]
    fn without_a_mark_the_same_text_stands_alone() {
        let rows = banner(&Palette::dark(), "0.1.0", vec![Line::from("cwd /tmp")], false, TALL);
        let text: Vec<String> = rows.iter().map(plain).collect();
        assert_eq!(
            text,
            ["  Drakon  v0.1.0", "  Give the model full rein!", "  ", "  cwd /tmp"]
        );
    }
}
