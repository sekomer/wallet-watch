//! When the phones ring: a few times after a movement, as one ring may not wake anybody.

use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::bark::{Bark, TIMEOUT, at_once};
use crate::log;

const RINGS: u32 = 3;
/// From one ring to the next. A ring plays for 30 seconds.
const RING_GAP: Duration = Duration::from_secs(40);
const RETRY_GAP: Duration = Duration::from_secs(20);
/// After this long a movement is no longer worth waking somebody for.
const GIVE_UP: Duration = Duration::from_secs(600);

/// The schedule alone, told the time and what came of each ring.
#[derive(Default)]
pub struct Alarm {
    rings_left: u32,
    ends: Option<Instant>,
    /// Set by the last ring, accepted or not. A new movement does not get around it.
    not_before: Option<Instant>,
    failing: bool,
}

impl Alarm {
    /// Something moved: all rings are due again.
    pub fn raise(&mut self, now: Instant) {
        if self.due_in(now).is_none() {
            self.failing = false;
        }
        self.rings_left = RINGS;
        self.ends = Some(now + GIVE_UP);
    }

    /// The time until the next ring, or `None` when no more is due.
    pub fn due_in(&self, now: Instant) -> Option<Duration> {
        let ends = self.ends.filter(|_| self.rings_left > 0)?;
        let due = self.not_before.map_or(now, |earliest| earliest.max(now));
        (due < ends).then(|| due - now)
    }

    pub fn rang(&mut self, now: Instant) {
        self.rings_left = self.rings_left.saturating_sub(1);
        self.not_before = Some(now + RING_GAP);
        self.failing = false;
    }

    /// Returns whether it is time for the one warning.
    pub fn failed(&mut self, now: Instant) -> bool {
        self.not_before = Some(now + RETRY_GAP);
        !std::mem::replace(&mut self.failing, true)
    }
}

/// A phone and its own alarm: one that fails is tried again without ringing the others.
struct Phone {
    bark: Bark,
    alarm: Alarm,
}

impl Phone {
    /// Tells the phones apart in a line; empty for a single phone without a label.
    fn tag(&self) -> String {
        let name = self.bark.name();
        name.map_or_else(String::new, |name| format!(" ({name})"))
    }
}

/// The phones that a movement rings, possibly none.
pub struct Phones(Vec<Phone>);

impl Phones {
    pub fn new(barks: Vec<Bark>) -> Self {
        let phone = |bark| Phone {
            bark,
            alarm: Alarm::default(),
        };
        Self(barks.into_iter().map(phone).collect())
    }

    /// Asks once whether the keys are accepted, and says so in one line for each phone.
    pub fn check(&self) -> Vec<String> {
        let barks: Vec<&Bark> = self.0.iter().map(|phone| &phone.bark).collect();
        let results = at_once(&barks, Bark::check);
        self.0
            .iter()
            .zip(results)
            .map(|(phone, result)| match result {
                Ok(()) => format!("phone alarm{}: connected", phone.tag()),
                Err(error) => format!("phone alarm{}: NOT working, {error}", phone.tag()),
            })
            .collect()
    }

    pub fn raise(&mut self, now: Instant) {
        for phone in &mut self.0 {
            phone.alarm.raise(now);
        }
    }

    /// The time until the next ring of any phone.
    pub fn due_in(&self, now: Instant) -> Option<Duration> {
        let phones = self.0.iter();
        phones.filter_map(|phone| phone.alarm.due_in(now)).min()
    }

    /// Rings the phones that are due at `now`, all at the same time.
    pub fn ring_if_due(&mut self, now: Instant) {
        let mut due: Vec<&mut Phone> = self
            .0
            .iter_mut()
            .filter(|phone| phone.alarm.due_in(now) == Some(Duration::ZERO))
            .collect();
        let started = Instant::now();
        let barks: Vec<&Bark> = due.iter().map(|phone| &phone.bark).collect();
        let results = at_once(&barks, Bark::ring);
        // The gaps start when the requests are over, however long they took. They start together:
        // phones that drift apart would each cost a timeout of their own.
        let now = now + started.elapsed();
        for (phone, result) in due.iter_mut().zip(results) {
            match result {
                Ok(()) => phone.alarm.rang(now),
                Err(error) => {
                    if phone.alarm.failed(now) {
                        let tag = phone.tag();
                        log!("warning: the phone{tag} did not ring, trying again: {error}");
                    }
                }
            }
        }
    }

    /// Sleeps for `time` and rings in between. A ring that could outlast `round_left` waits for
    /// the next round, so that a slow Bark does not hold up that round.
    pub fn rest(&mut self, time: Duration, round_left: Duration) {
        let start = Instant::now();
        loop {
            let now = Instant::now();
            let rested = now - start;
            let time = time.saturating_sub(rested);
            let round_left = round_left.saturating_sub(rested);
            let Some(wait) = self
                .due_in(now)
                .filter(|&wait| wait <= time && wait + TIMEOUT <= round_left)
            else {
                sleep(time);
                return;
            };
            sleep(wait);
            self.ring_if_due(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seconds(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    /// Runs the schedule from `from` until nothing is due. Yields the seconds after `start` at
    /// which it rang, and how many warnings it gave.
    fn play(
        alarm: &mut Alarm,
        start: Instant,
        from: u64,
        accepts: impl Fn(u64) -> bool,
    ) -> (Vec<u64>, usize) {
        let mut now = start + seconds(from);
        let (mut rings, mut warnings) = (Vec::new(), 0);
        while let Some(wait) = alarm.due_in(now) {
            now += wait;
            let at = (now - start).as_secs();
            rings.push(at);
            if accepts(at) {
                alarm.rang(now);
            } else if alarm.failed(now) {
                warnings += 1;
            }
        }
        (rings, warnings)
    }

    #[test]
    fn a_movement_rings_three_times() {
        let start = Instant::now();
        let mut alarm = Alarm::default();
        assert_eq!(alarm.due_in(start), None);
        alarm.raise(start);
        assert_eq!(play(&mut alarm, start, 0, |_| true), (vec![0, 40, 80], 0));
        alarm.raise(start + seconds(1000));
        let again = play(&mut alarm, start, 1000, |_| true);
        assert_eq!(again, (vec![1000, 1040, 1080], 0));
    }

    #[test]
    fn a_failed_ring_does_not_count_and_is_warned_about_once() {
        let start = Instant::now();
        let mut alarm = Alarm::default();
        alarm.raise(start);
        let played = play(&mut alarm, start, 0, |at| at >= 60);
        assert_eq!(played, (vec![0, 20, 40, 60, 100, 140], 1));
    }

    #[test]
    fn it_gives_up_ten_minutes_after_the_movement() {
        let start = Instant::now();
        let mut alarm = Alarm::default();
        alarm.raise(start);
        let (rings, warnings) = play(&mut alarm, start, 0, |_| false);
        assert_eq!((rings.len(), rings.last(), warnings), (30, Some(&580), 1));
        // the next movement gets its own warning
        alarm.raise(start + seconds(1000));
        assert_eq!(play(&mut alarm, start, 1000, |_| false).1, 1);
    }

    #[test]
    fn a_new_movement_starts_the_count_again_but_keeps_the_gap() {
        let start = Instant::now();
        let mut alarm = Alarm::default();
        alarm.raise(start);
        // two networks in one round are one alarm
        alarm.raise(start);
        alarm.rang(start);
        alarm.rang(start + seconds(40));
        alarm.raise(start + seconds(50));
        assert_eq!(play(&mut alarm, start, 50, |_| true).0, [80, 120, 160]);
        alarm.raise(start + seconds(170));
        assert_eq!(play(&mut alarm, start, 170, |_| true).0, [200, 240, 280]);
    }

    #[test]
    fn a_new_movement_does_not_hurry_a_failing_alarm() {
        let start = Instant::now();
        let mut alarm = Alarm::default();
        alarm.raise(start);
        assert!(alarm.failed(start));
        alarm.raise(start + seconds(5));
        assert_eq!(alarm.due_in(start + seconds(5)), Some(seconds(15)));
        assert!(!alarm.failed(start + seconds(20)));
    }
}
