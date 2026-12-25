//! Incidents: findings with a start, an end and a peak.
//!
//! `compute()` answers "what is wrong at this tick". An incident is the run
//! of consecutive ticks over which one rule kept answering, which is what a
//! person means by "that thing that happened at 10:31". The list outlives
//! the finding, so a problem that cleared can still be looked up.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime};

use super::{Insight, Severity};
use crate::app::TabId;

/// A rule that goes quiet for up to this many ticks and fires again is still
/// the same incident. Without it a value sitting on a threshold would list
/// one incident per wobble.
const MAX_GAP_TICKS: u64 = 3;

/// Incidents kept, newest last.
const MAX_INCIDENTS: usize = 200;

#[derive(Debug, Clone)]
pub struct Incident {
    pub rule: &'static str,
    /// Highest severity reached, with the title and body of the worst tick.
    pub severity: Severity,
    pub title: String,
    pub body: Vec<String>,
    pub culprit: Option<String>,
    pub tab: TabId,
    value: f32,
    /// First and last tick, counted from the start of the session.
    pub start: u64,
    pub end: u64,
    pub started: SystemTime,
    pub ended: SystemTime,
}

impl Incident {
    pub fn duration(&self) -> Duration {
        self.ended.duration_since(self.started).unwrap_or_default()
    }

    pub fn contains(&self, tick: u64) -> bool {
        (self.start..=self.end).contains(&tick)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Incidents {
    list: VecDeque<Incident>,
}

impl Incidents {
    /// Extend or open incidents for the findings of tick `tick`. Ticks must
    /// arrive in order.
    pub fn record(&mut self, tick: u64, at: SystemTime, findings: &[Insight]) {
        for f in findings {
            // Derived from the other cards, not an event of its own.
            if f.rule == super::SHARED_CAUSE {
                continue;
            }
            let open = self
                .list
                .iter_mut()
                .rev()
                .find(|i| i.rule == f.rule)
                .filter(|i| tick.saturating_sub(i.end) <= MAX_GAP_TICKS);
            match open {
                Some(i) => {
                    i.end = tick;
                    i.ended = at;
                    if (f.severity, f.value) > (i.severity, i.value) {
                        i.severity = f.severity;
                        i.value = f.value;
                        i.title.clone_from(&f.title);
                        i.body.clone_from(&f.body);
                        i.tab = f.suggested_tab;
                    }
                    if f.culprit.is_some() && i.culprit.is_none() {
                        i.culprit.clone_from(&f.culprit);
                    }
                }
                None => {
                    self.list.push_back(Incident {
                        rule: f.rule,
                        severity: f.severity,
                        title: f.title.clone(),
                        body: f.body.clone(),
                        culprit: f.culprit.clone(),
                        tab: f.suggested_tab,
                        value: f.value,
                        start: tick,
                        end: tick,
                        started: at,
                        ended: at,
                    });
                    if self.list.len() > MAX_INCIDENTS {
                        self.list.pop_front();
                    }
                }
            }
        }
    }

    /// Oldest first, by the tick each one started on.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Incident> {
        self.list.iter()
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The last incident that started before `tick`.
    pub fn before(&self, tick: u64) -> Option<&Incident> {
        self.list.iter().rev().find(|i| i.start < tick)
    }

    /// The first incident that starts after `tick`.
    pub fn after(&self, tick: u64) -> Option<&Incident> {
        self.list.iter().find(|i| i.start > tick)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(rule: &'static str, severity: Severity, title: &str) -> Insight {
        Insight {
            rule,
            severity,
            title: title.into(),
            body: Vec::new(),
            suggested_tab: TabId::Cpu,
            culprit: None,
            value: 0.0,
        }
    }

    fn at(tick: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(tick)
    }

    fn feed(log: &mut Incidents, tick: u64, findings: &[Insight]) {
        log.record(tick, at(tick), findings);
    }

    #[test]
    fn a_run_of_one_rule_is_one_incident_with_its_peak() {
        let mut log = Incidents::default();
        feed(&mut log, 5, &[finding("a", Severity::Warn, "60%")]);
        feed(&mut log, 6, &[finding("a", Severity::Crit, "95%")]);
        feed(&mut log, 7, &[finding("a", Severity::Warn, "70%")]);
        assert_eq!(log.len(), 1);
        let i = log.iter().next().unwrap();
        assert_eq!((i.start, i.end), (5, 7));
        assert_eq!(i.severity, Severity::Crit);
        assert_eq!(i.title, "95%");
        assert_eq!(i.duration(), Duration::from_secs(2));
    }

    #[test]
    fn a_short_gap_joins_and_a_long_one_splits() {
        let mut log = Incidents::default();
        feed(&mut log, 1, &[finding("a", Severity::Warn, "x")]);
        feed(&mut log, 4, &[finding("a", Severity::Warn, "x")]);
        assert_eq!(log.len(), 1);
        feed(&mut log, 8, &[finding("a", Severity::Warn, "x")]);
        assert_eq!(log.len(), 2);
    }

    #[test]
    fn rules_do_not_join_each_other() {
        let mut log = Incidents::default();
        let both = [
            finding("a", Severity::Warn, "x"),
            finding("b", Severity::Warn, "y"),
        ];
        feed(&mut log, 1, &both);
        feed(&mut log, 2, &both);
        assert_eq!(log.len(), 2);
    }

    #[test]
    fn before_and_after_step_through_starts() {
        let mut log = Incidents::default();
        for t in [10, 20, 30] {
            feed(&mut log, t, &[finding("a", Severity::Warn, "x")]);
        }
        assert_eq!(log.before(20).unwrap().start, 10);
        assert_eq!(log.after(20).unwrap().start, 30);
        assert_eq!(log.before(25).unwrap().start, 20);
        assert!(log.before(10).is_none());
        assert!(log.after(30).is_none());
    }

    #[test]
    fn the_list_is_bounded() {
        let mut log = Incidents::default();
        for t in 0..(MAX_INCIDENTS as u64 + 50) {
            feed(&mut log, t * 100, &[finding("a", Severity::Warn, "x")]);
        }
        assert_eq!(log.len(), MAX_INCIDENTS);
        assert_eq!(log.iter().next().unwrap().start, 5000);
    }
}
