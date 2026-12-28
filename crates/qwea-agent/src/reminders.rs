use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Most reminders that can wait at once.
const MAX: usize = 20;
/// Start of a note given back.
const NOTE: &str = "[Reminder you set ";
/// Longest single sleep. Timers stand still while the machine is suspended, so the clock is read
/// again after it.
const RECHECK: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct Reminder {
    after: Duration,
    /// Stands still while the machine is suspended.
    timer: Instant,
    /// Can be set back.
    clock: SystemTime,
    note: Box<str>,
}

impl Reminder {
    fn elapsed(&self) -> Duration {
        let clock = self.clock.elapsed().unwrap_or_default();
        self.timer.elapsed().max(clock)
    }

    fn left(&self) -> Duration {
        self.after.saturating_sub(self.elapsed())
    }
}

/// Notes the model gets back at a time it chose. They end with the process. Clones share them.
#[derive(Clone, Debug, Default)]
pub struct Reminders(Arc<Mutex<Vec<Reminder>>>);

impl Reminders {
    /// Give `note` back after `after`. `false` when too many are waiting.
    #[must_use]
    pub fn add(&self, after: Duration, note: Box<str>) -> bool {
        let Ok(mut all) = self.0.lock() else {
            return false;
        };
        if all.len() >= MAX {
            return false;
        }
        all.push(Reminder {
            after,
            timer: Instant::now(),
            clock: SystemTime::now(),
            note,
        });
        all.sort_by_key(Reminder::left);
        true
    }

    /// Forget all reminders; how many there were.
    #[must_use]
    pub fn clear(&self) -> usize {
        self.0.lock().map_or(0, |mut r| r.drain(..).count())
    }

    /// The waiting notes with the time left, soonest first.
    #[must_use]
    pub fn waiting(&self) -> Vec<(Duration, Box<str>)> {
        self.0.lock().map_or_else(
            |_| Vec::new(),
            |all| all.iter().map(|r| (r.left(), r.note.clone())).collect(),
        )
    }

    /// Take the reminders that are due, as messages for the model.
    pub(crate) fn take_due(&self) -> Vec<Box<str>> {
        let Ok(mut all) = self.0.lock() else {
            return Vec::new();
        };
        all.extract_if(.., |r| r.left().is_zero())
            .map(|r| format!("{NOTE}{} ago] {}", span(r.elapsed()), r.note).into())
            .collect()
    }

    /// Wait for the next reminder and take what is due. Never returns without one. Dropping the
    /// future loses nothing.
    pub async fn next(&self) -> String {
        loop {
            let due = self.take_due();
            if !due.is_empty() {
                return due.join("\n");
            }
            match self.waiting().first() {
                Some((left, _)) => tokio::time::sleep(RECHECK.min(*left)).await,
                None => std::future::pending().await,
            }
        }
    }
}

/// Whether a message is a note the model left for itself and not something the user wrote.
pub(crate) fn is_reminder(text: &str) -> bool {
    text.starts_with(NOTE)
}

/// `90 s`, `5 min` or `2 h 5 min`.
#[must_use]
pub fn span(d: Duration) -> String {
    let secs = d.as_secs();
    let (hours, mins) = (secs / 3600, secs / 60 % 60);
    match (hours, mins) {
        (0, 0..=1) => format!("{secs} s"),
        (0, _) => format!("{mins} min"),
        (_, 0) => format!("{hours} h"),
        _ => format!("{hours} h {mins} min"),
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use super::{MAX, Reminders, span};

    #[tokio::test]
    async fn reminders_come_back_in_order_and_once() {
        let r = Reminders::default();
        assert!(r.add(Duration::from_hours(1), "later".into()));
        assert!(r.add(Duration::from_millis(80), "second".into()));
        assert!(r.add(Duration::from_millis(20), "first".into()));
        let first = r.next().await;
        assert_eq!(first, "[Reminder you set 0 s ago] first");
        // A dropped wait loses nothing.
        let cut = tokio::time::timeout(Duration::from_millis(5), r.next()).await;
        assert!(cut.is_err());
        assert!(r.next().await.ends_with("second"));
        assert!(r.take_due().is_empty());
        assert_eq!(&*r.waiting()[0].1, "later");
        assert_eq!((r.clear(), r.waiting().len()), (1, 0));
        let none = tokio::time::timeout(Duration::from_millis(5), r.next()).await;
        assert!(none.is_err());
    }

    #[test]
    fn the_number_is_limited() {
        let r = Reminders::default();
        let added = (0..=MAX).filter(|_| r.add(Duration::from_secs(60), "x".into()));
        assert_eq!(added.count(), 20);
    }

    #[test]
    fn spans_read_well() {
        let s = |n| span(Duration::from_secs(n));
        assert_eq!([s(90), s(300), s(7200)], ["90 s", "5 min", "2 h"]);
        assert_eq!(s(7500), "2 h 5 min");
    }
}
