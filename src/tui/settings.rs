//! Layout preferences, shared by every session in `$BOOBA_HOME/settings.json`.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Settings {
    /// Shared terminal below the task list instead of above it.
    pub term_bottom: bool,
    /// Percent of the width for the terminal and task list column.
    pub side_width: u16,
    /// Percent of the width for the objectives column.
    pub objectives_width: u16,
    /// Percent of the side column's height for the shared terminal.
    pub term_height: u16,
    pub key_bar: bool,
    /// Shift+arrows move between panes, even from the shared terminal.
    pub shift_arrows: bool,
    /// Draw images in conversations instead of only naming them.
    pub inline_images: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            term_bottom: false,
            side_width: 30,
            objectives_width: 18,
            term_height: 55,
            key_bar: true,
            shift_arrows: true,
            inline_images: true,
        }
    }
}

const MIN_COLUMN: u16 = 15;
const MIN_CENTER: u16 = 20;

impl Settings {
    fn path() -> Option<PathBuf> {
        crate::paths::home()
            .ok()
            .map(|home| home.join("settings.json"))
    }

    pub fn display_path() -> String {
        let path = Self::path()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        match std::env::var("HOME") {
            Ok(home) if !home.is_empty() => path.replacen(&home, "~", 1),
            _ => path,
        }
    }

    pub fn load() -> Self {
        let mut s: Settings = Self::path()
            .and_then(|p| fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let side = s.side_width;
        s.side_width = MIN_COLUMN;
        s.set_objectives_width(s.objectives_width);
        s.set_side_width(side);
        s.set_term_height(s.term_height);
        s
    }

    pub fn save(&self) {
        let Some(path) = Self::path() else { return };
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            let _ = fs::write(path, json);
        }
    }

    fn room(others: u16) -> u16 {
        (100 - MIN_CENTER).saturating_sub(others).max(MIN_COLUMN)
    }

    pub fn set_side_width(&mut self, pct: u16) {
        self.side_width = pct.clamp(MIN_COLUMN, Self::room(self.objectives_width));
    }

    pub fn set_objectives_width(&mut self, pct: u16) {
        self.objectives_width = pct.clamp(MIN_COLUMN, Self::room(self.side_width));
    }

    pub fn set_term_height(&mut self, pct: u16) {
        self.term_height = pct.clamp(20, 80);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Field {
    TermPosition,
    SideWidth,
    ObjectivesWidth,
    TermHeight,
    KeyBar,
    ShiftArrows,
    Images,
}

pub const FIELDS: [Field; 7] = [
    Field::TermPosition,
    Field::SideWidth,
    Field::ObjectivesWidth,
    Field::TermHeight,
    Field::KeyBar,
    Field::ShiftArrows,
    Field::Images,
];

impl Field {
    pub fn label(self) -> &'static str {
        match self {
            Field::TermPosition => "shared terminal",
            Field::SideWidth => "terminal column width",
            Field::ObjectivesWidth => "objectives width",
            Field::TermHeight => "terminal height",
            Field::KeyBar => "key bar",
            Field::ShiftArrows => "shift+arrows",
            Field::Images => "images",
        }
    }

    pub fn value(self, s: &Settings) -> String {
        let pick = |on: bool, yes: &str, no: &str| if on { yes } else { no }.to_string();
        match self {
            Field::TermPosition => pick(s.term_bottom, "below tasks", "above tasks"),
            Field::SideWidth => format!("{}%", s.side_width),
            Field::ObjectivesWidth => format!("{}%", s.objectives_width),
            Field::TermHeight => format!("{}%", s.term_height),
            Field::KeyBar => pick(s.key_bar, "shown", "hidden"),
            Field::ShiftArrows => pick(s.shift_arrows, "switch panes", "go to the terminal"),
            Field::Images => pick(s.inline_images, "drawn inline", "names only"),
        }
    }

    pub fn about(self) -> &'static str {
        match self {
            Field::TermPosition => "The shared terminal sits above or below the task list.",
            Field::SideWidth => "Width of the column with the shared terminal and task list.",
            Field::ObjectivesWidth => "Width of the objectives column.",
            Field::TermHeight => "How much of its column the shared terminal gets.",
            Field::KeyBar => "The hint bar along the bottom of the screen.",
            Field::ShiftArrows => {
                "Jump between panes from anywhere, or let the shared terminal receive shift+arrows."
            }
            Field::Images => {
                "Images you attach and images tools return (screenshots, files an agent reads). Sharp in kitty, Ghostty, \
                 iTerm2 and WezTerm; other terminals get a blocky preview."
            }
        }
    }

    /// `step` is -1 (left), 1 (right) or 0 (Enter/click: toggles on/off settings).
    pub fn change(self, s: &mut Settings, step: i16) {
        match self {
            Field::TermPosition => s.term_bottom = (step == 0 && !s.term_bottom) || step == 1,
            Field::SideWidth => s.set_side_width(s.side_width.saturating_add_signed(step * 2)),
            Field::ObjectivesWidth => {
                s.set_objectives_width(s.objectives_width.saturating_add_signed(step * 2))
            }
            Field::TermHeight => s.set_term_height(s.term_height.saturating_add_signed(step * 5)),
            Field::KeyBar => s.key_bar = !s.key_bar,
            Field::ShiftArrows => s.shift_arrows = !s.shift_arrows,
            Field::Images => s.inline_images = !s.inline_images,
        }
    }
}
