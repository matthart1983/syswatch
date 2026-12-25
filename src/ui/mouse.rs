//! What a click does. Drawing a frame records where the clickable things are,
//! so a click always hits what is on screen.

use std::cell::RefCell;

use ratatui::layout::{Position, Rect};

use crate::app::TabId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Tab(TabId),
    /// The header while looking back: return to the newest sample.
    Newest,
    /// A history graph of this many samples; the column picks the moment.
    Graph(usize),
    /// Start of an incident, by tick.
    Incident(u64),
    /// Rows of the tab's list, by index.
    Proc(usize),
    Service(usize),
    Finding(usize),
    /// A row of the settings popup.
    Setting(usize),
}

/// The clickable areas of the last frame. Rendering only has `&App`, hence
/// the `RefCell`.
#[derive(Debug, Default)]
pub struct Hits(RefCell<Vec<(Rect, Hit)>>);

impl Hits {
    pub fn clear(&self) {
        self.0.borrow_mut().clear();
    }

    pub fn add(&self, area: Rect, hit: Hit) {
        self.0.borrow_mut().push((area, hit));
    }

    #[cfg(test)]
    pub fn all(&self) -> Vec<(Rect, Hit)> {
        self.0.borrow().clone()
    }

    /// What is at a cell: the last thing drawn there.
    pub fn at(&self, x: u16, y: u16) -> Option<(Rect, Hit)> {
        self.0
            .borrow()
            .iter()
            .rev()
            .find(|(r, _)| r.contains(Position::new(x, y)))
            .copied()
    }
}
