//! The list of incidents, as Timeline, Overview and Insights show it.

use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    Frame,
};

use crate::app::App;
use crate::insights::Incident;
use crate::ui::kit;
use crate::ui::mouse::Hit;

/// Every incident with its number, newest first. The numbers are the ones on
/// Timeline's incident lane and count from the start of the session.
pub fn newest_first(app: &App) -> impl Iterator<Item = (usize, &Incident)> {
    let n = app.history.incidents.len();
    app.history
        .incidents
        .iter()
        .rev()
        .enumerate()
        .map(move |(i, inc)| (n - i, inc))
}

/// The incident going on at the displayed moment; the worst of several.
pub fn current(app: &App) -> Option<&Incident> {
    let tick = app.history.tick_at(app.scrub_offset);
    app.history
        .incidents
        .iter()
        .filter(|i| i.contains(tick))
        .max_by_key(|i| i.severity)
}

/// Two lines each, and a blank one between them where there is room. Returns
/// how many were drawn.
pub fn draw_list<'a>(
    f: &mut Frame,
    area: Rect,
    app: &App,
    items: impl Iterator<Item = (usize, &'a Incident)>,
    selected: Option<usize>,
) -> usize {
    let items: Vec<_> = items.collect();
    let step = if items.len() * 3 <= area.height as usize + 1 {
        3
    } else {
        2
    };
    let fit = (area.height as usize + step - 2) / step;
    let first = selected.unwrap_or(0).saturating_sub(fit.saturating_sub(1));
    let here = app.history.tick_at(app.scrub_offset);
    let end = area.right();
    let mut drawn = 0;
    for (i, (number, inc)) in items.iter().enumerate().skip(first).take(fit) {
        let y = area.y + (drawn * step) as u16;
        let both = Rect {
            y,
            height: 2,
            ..area
        };
        app.hits
            .add(both.intersection(area), Hit::Incident(inc.start));
        if selected == Some(i) {
            kit::select(
                f,
                Rect {
                    height: 1,
                    y,
                    ..area
                },
                y,
            );
        }
        let color = Style::default().fg(kit::severity_color(inc.severity));
        kit::put(f, area.x, y, area.x + 3, &number.to_string(), color);
        kit::put(
            f,
            area.x + 3,
            y,
            end,
            &kit::clock(inc.started),
            kit::muted(),
        );
        let newest = app.history.ticks.saturating_sub(1);
        let lasted = if inc.end >= newest && !app.replay_mode {
            "still on".to_string()
        } else {
            kit::span(inc.duration().max(std::time::Duration::from_secs(1)))
        };
        let room = end.saturating_sub(lasted.len() as u16 + 1);
        let title = if inc.contains(here) {
            kit::bold()
        } else {
            kit::plain()
        };
        kit::put(f, area.x + 13, y, room, &inc.title, title);
        kit::put_right(f, area.x + 13, y, end, &lasted, kit::muted());
        if y + 1 < area.bottom() {
            let detail = inc.body.first().map_or("", String::as_str);
            kit::put(
                f,
                area.x + 13,
                y + 1,
                end,
                detail,
                kit::muted().remove_modifier(Modifier::BOLD),
            );
        }
        drawn += 1;
    }
    drawn
}
