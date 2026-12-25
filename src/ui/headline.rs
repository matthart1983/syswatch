//! The one sentence at the top of every view: the worst finding at the
//! displayed moment, or that nothing is wrong.

use ratatui::style::Color;

use crate::app::{App, Snapshot};
use crate::ui::{kit, palette as p, widgets::human_bytes};

pub struct Headline {
    pub color: Color,
    pub title: String,
    pub detail: String,
    pub quiet: bool,
}

pub fn headline(app: &App, snap: &Snapshot) -> Headline {
    // Findings come sorted, worst first. The card that joins others repeats
    // them, so it never leads.
    let worst = app
        .displayed_findings()
        .iter()
        .find(|i| i.rule != crate::insights::SHARED_CAUSE);
    if let Some(i) = worst {
        return Headline {
            color: kit::severity_color(i.severity),
            title: i.title.clone(),
            detail: i.body.first().cloned().unwrap_or_default(),
            quiet: false,
        };
    }
    let mut detail = format!(
        "cpu {:.0}%, memory {} of {}",
        snap.cpu.usage_pct,
        human_bytes(snap.mem.used_bytes),
        human_bytes(snap.mem.total_bytes)
    );
    if let Some(z) = snap.hottest_sensor() {
        detail += &format!(", hottest {:.0}\u{b0}", z.temp_c);
    }
    Headline {
        color: p::status_good(),
        title: "all quiet".into(),
        detail,
        quiet: true,
    }
}

/// Which moment is on screen, for the views that have no header bar.
/// `None` while live.
pub fn moment(app: &App, snap: &Snapshot) -> Option<String> {
    if app.scrub_offset == 0 {
        return None;
    }
    let newest = app.history.times.nth_back(0).copied().unwrap_or(snap.t);
    let ago = newest.duration_since(snap.t).unwrap_or_default();
    Some(format!("at {}  {} ago", kit::clock(snap.t), kit::span(ago)))
}
