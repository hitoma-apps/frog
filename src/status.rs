//! Status messages: the one place that decides what the status bar shows.
//!
//! There are two kinds of message:
//!
//! - **Notices** are things that happened: "Copied the code", "Could not save settings". They
//!   clear themselves after a short time. Errors stay until the user dismisses them.
//! - **Conditions** are things that are still true: "No connection to the server". A condition
//!   stays until the state that caused it clears it. It doesn't expire.
//!
//! The bar shows one message: the most important condition if there is one, otherwise the newest
//! notice. Every message is also written to the log when it starts and when it ends.
//!
//! Nothing here draws anything, so the rules can be tested without a window. The caller passes
//! the time in, which keeps the tests independent of the clock.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::log;

/// How bad a message is. The level sets its colour and its prefix, so colour isn't the only cue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Info,
    Success,
    Warning,
    Error,
}

impl Level {
    /// How long a notice of this level stays. `None` means until the user dismisses it.
    pub fn lifetime(self) -> Option<Duration> {
        match self {
            Level::Success => Some(Duration::from_secs(3)),
            Level::Info => Some(Duration::from_secs(4)),
            Level::Warning => Some(Duration::from_secs(6)),
            Level::Error => None,
        }
    }

    /// A short prefix for the text, so a level can be told apart without its colour.
    pub fn prefix(self) -> &'static str {
        match self {
            Level::Info => "",
            Level::Success => "✓ ",
            Level::Warning => "⚠ ",
            Level::Error => "✗ ",
        }
    }
}

/// How many notices are kept at most. The oldest go first. The log keeps the full history.
const MAX_NOTICES: usize = 20;

/// A notice that happened. `id` is what the user dismisses it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub id: u64,
    pub level: Level,
    pub text: String,
    shown_at: Instant,
}

/// A condition that's still true, identified by `key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    pub key: &'static str,
    pub level: Level,
    pub text: String,
}

/// What the status bar shows, and the text for its hover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shown<'a> {
    pub level: Level,
    pub text: &'a str,
    /// The notice's id, for a notice the user can dismiss. `None` for a condition.
    pub dismiss: Option<u64>,
}

/// The status messages the app has right now.
#[derive(Debug, Default)]
pub struct Status {
    notices: VecDeque<Notice>,
    conditions: Vec<Condition>,
    next_id: u64,
}

impl Status {
    pub fn new() -> Self {
        Self::default()
    }

    /// Shows a notice. The same text as the newest notice refreshes it rather than repeating it.
    /// Returns the notice's id, which `dismiss` takes.
    pub fn notify(&mut self, now: Instant, level: Level, text: impl Into<String>) -> u64 {
        let text = text.into();
        if let Some(last) = self.notices.back_mut()
            && last.text == text
            && last.level == level
        {
            last.shown_at = now;
            return last.id;
        }
        let id = self.next_id;
        self.next_id += 1;
        log::log("STATUS", format!("{level:?}: {text}"));
        self.notices.push_back(Notice {
            id,
            level,
            text,
            shown_at: now,
        });
        while self.notices.len() > MAX_NOTICES {
            self.notices.pop_front();
        }
        id
    }

    /// Removes a notice, if it's still there. Used when the user clicks its ×.
    pub fn dismiss(&mut self, id: u64) {
        self.notices.retain(|n| n.id != id);
    }

    /// Sets a condition, or replaces the text of one already set with this key.
    pub fn set_condition(&mut self, key: &'static str, level: Level, text: impl Into<String>) {
        let text = text.into();
        match self.conditions.iter_mut().find(|c| c.key == key) {
            Some(existing) if existing.text == text && existing.level == level => {}
            Some(existing) => {
                log::log("STATUS", format!("{key} {level:?}: {text}"));
                existing.level = level;
                existing.text = text;
            }
            None => {
                log::log("STATUS", format!("{key} {level:?}: {text}"));
                self.conditions.push(Condition { key, level, text });
            }
        }
    }

    /// Clears a condition, if it's set. Clearing one that isn't set does nothing.
    pub fn clear_condition(&mut self, key: &'static str) {
        if let Some(pos) = self.conditions.iter().position(|c| c.key == key) {
            self.conditions.remove(pos);
            log::log("STATUS", format!("{key} cleared"));
        }
    }

    /// Drops the notices whose time is up. Call this before reading the status.
    pub fn expire(&mut self, now: Instant) {
        self.notices.retain(|n| match n.level.lifetime() {
            Some(life) => now.duration_since(n.shown_at) < life,
            None => true,
        });
    }

    /// The message the bar shows: the most serious condition, otherwise the newest notice.
    /// Conditions of the same level keep the order they were set in.
    pub fn current(&self) -> Option<Shown<'_>> {
        let worst = self
            .conditions
            .iter()
            .fold(None::<&Condition>, |best, c| match best {
                Some(b) if b.level >= c.level => Some(b),
                _ => Some(c),
            });
        if let Some(c) = worst {
            return Some(Shown {
                level: c.level,
                text: &c.text,
                dismiss: None,
            });
        }
        self.notices.back().map(|n| Shown {
            level: n.level,
            text: &n.text,
            dismiss: Some(n.id),
        })
    }

    /// Every message that's showing, for the bar's hover: conditions first, then notices, newest
    /// first.
    pub fn all(&self) -> Vec<Shown<'_>> {
        self.conditions
            .iter()
            .map(|c| Shown {
                level: c.level,
                text: &c.text,
                dismiss: None,
            })
            .chain(self.notices.iter().rev().map(|n| Shown {
                level: n.level,
                text: &n.text,
                dismiss: Some(n.id),
            }))
            .collect()
    }

    /// When the next notice runs out, if any. The window asks to be drawn again then, so a
    /// notice clears on time without the window redrawing all the time.
    pub fn next_expiry(&self) -> Option<Instant> {
        self.notices
            .iter()
            .filter_map(|n| n.level.lifetime().map(|life| n.shown_at + life))
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, secs: u64) -> Instant {
        start + Duration::from_secs(secs)
    }

    #[test]
    fn a_notice_clears_after_its_lifetime() {
        let t0 = Instant::now();
        let mut s = Status::new();
        s.notify(t0, Level::Success, "Copied");
        s.expire(at(t0, 2));
        assert_eq!(s.current().map(|c| c.text), Some("Copied"));
        s.expire(at(t0, 3));
        assert_eq!(s.current(), None);
    }

    #[test]
    fn an_error_stays_until_it_is_dismissed() {
        let t0 = Instant::now();
        let mut s = Status::new();
        let id = s.notify(t0, Level::Error, "Could not save settings");
        s.expire(at(t0, 3600));
        assert_eq!(s.current().map(|c| c.level), Some(Level::Error));
        s.dismiss(id);
        assert_eq!(s.current(), None);
    }

    #[test]
    fn the_newest_notice_is_shown() {
        let t0 = Instant::now();
        let mut s = Status::new();
        s.notify(t0, Level::Info, "first");
        s.notify(t0, Level::Info, "second");
        assert_eq!(s.current().map(|c| c.text), Some("second"));
    }

    #[test]
    fn the_same_text_refreshes_instead_of_repeating() {
        let t0 = Instant::now();
        let mut s = Status::new();
        let first = s.notify(t0, Level::Info, "Saved");
        let again = s.notify(at(t0, 3), Level::Info, "Saved");
        assert_eq!(first, again);
        assert_eq!(s.all().len(), 1);
        // Refreshed at 3 s, so it's still showing at 5 s.
        s.expire(at(t0, 5));
        assert_eq!(s.current().map(|c| c.text), Some("Saved"));
    }

    #[test]
    fn a_condition_outlives_notices_and_shadows_them() {
        let t0 = Instant::now();
        let mut s = Status::new();
        s.set_condition("connection", Level::Error, "No connection to the server");
        s.notify(t0, Level::Success, "Copied");
        s.expire(at(t0, 60));
        let shown = s.current().unwrap();
        assert_eq!(shown.text, "No connection to the server");
        assert_eq!(shown.level, Level::Error);
    }

    #[test]
    fn the_most_serious_condition_is_shown() {
        let mut s = Status::new();
        s.set_condition("cache", Level::Info, "Opening the cache");
        s.set_condition("connection", Level::Warning, "Reconnecting");
        assert_eq!(s.current().map(|c| c.text), Some("Reconnecting"));
        s.set_condition("crash", Level::Error, "The worker stopped");
        assert_eq!(s.current().map(|c| c.text), Some("The worker stopped"));
    }

    #[test]
    fn a_condition_is_replaced_and_cleared_by_its_key() {
        let mut s = Status::new();
        s.set_condition("connection", Level::Warning, "Reconnecting");
        s.set_condition("connection", Level::Error, "No connection");
        assert_eq!(s.all().len(), 1);
        assert_eq!(s.current().map(|c| c.text), Some("No connection"));
        s.clear_condition("connection");
        assert_eq!(s.current(), None);
        // Clearing again is harmless.
        s.clear_condition("connection");
    }

    #[test]
    fn the_next_expiry_is_the_soonest_transient_notice() {
        let t0 = Instant::now();
        let mut s = Status::new();
        assert_eq!(s.next_expiry(), None);
        s.notify(t0, Level::Success, "a");
        s.notify(at(t0, 1), Level::Info, "b");
        s.notify(t0, Level::Error, "c");
        // Success ends at 3 s, Info at 5 s, and the error never ends.
        assert_eq!(s.next_expiry(), Some(at(t0, 3)));
    }

    #[test]
    fn the_notice_list_is_capped() {
        let t0 = Instant::now();
        let mut s = Status::new();
        for i in 0..(MAX_NOTICES + 5) {
            s.notify(t0, Level::Error, format!("message {i}"));
        }
        assert_eq!(s.all().len(), MAX_NOTICES);
        assert_eq!(
            s.current().map(|c| c.text.to_owned()),
            Some(format!("message {}", MAX_NOTICES + 4))
        );
    }

    #[test]
    fn the_hover_lists_conditions_then_notices_newest_first() {
        let t0 = Instant::now();
        let mut s = Status::new();
        s.notify(t0, Level::Info, "older");
        s.notify(t0, Level::Info, "newer");
        s.set_condition("connection", Level::Error, "offline");
        let texts: Vec<&str> = s.all().iter().map(|c| c.text).collect();
        assert_eq!(texts, vec!["offline", "newer", "older"]);
    }

    #[test]
    fn levels_are_ordered_by_seriousness() {
        assert!(Level::Info < Level::Success);
        assert!(Level::Success < Level::Warning);
        assert!(Level::Warning < Level::Error);
    }
}
