//! Drakon native interactive terminal UI (`ratatui` + `crossterm`):
//! full-screen & inline modes, Markdown rendering, pickers, theme detection,
//! and the 30 fps OKLCH context-bar slam animation.

use thiserror::Error;

pub mod brand;
pub mod composer;
pub mod dragon;
pub mod footer;
pub mod input;
pub mod markdown;
pub mod meter;
pub mod stats;
pub mod style;
pub mod terminal_theme;
pub mod tui;
pub mod ui;

pub use style::{Palette, Rgb, Theme};

#[derive(Debug, Error)]
pub enum TuiError {
    #[error("core error: {0}")]
    Core(#[from] drakon_core::CoreError),
    #[error("runtime error: {0}")]
    Runtime(#[from] drakon_runtime::RuntimeError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, TuiError>;
