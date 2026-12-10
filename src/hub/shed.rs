//! Load shedding by measured waiting (Phase A, decision 9): the formulas of the
//! machine limits cannot know how fast a CPU is, nor what the proxy takes of it, so
//! the hub watches how long requests wait for the database (the writer's and the
//! readers' gates) and sheds when that grows.
//!
//! The wait is smoothed (an exponentially weighted mean of the waits, so one slow
//! moment does not trip it). Over `[limits] shed_wait_ms` a new held call is answered
//! at once (the clients fall back to their checks of 15–30 s, as over
//! `max_held_calls`); over twice that, the requests that may be shed (a device's or
//! an outsider's read, never a write, a sync, the library's own token or
//! `/api/info`) are answered `503 busy` with `Retry-After`. The hub leaves shedding
//! only after the wait stayed under half the threshold for [`CALM_SECS`] (no
//! flapping), or when no request waited at all for that long. Times are the hub's
//! clock (Unix seconds), so tests can move it.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

/// Seconds the wait must stay under half the threshold before shedding stops.
pub const CALM_SECS: i64 = 10;

/// How long a shed request is asked to wait (`Retry-After`).
pub const RETRY_AFTER: Duration = Duration::from_secs(5);

/// The weight of a new wait in the smoothed wait.
const WEIGHT: f64 = 0.2;

/// The waits kept for the minute's median and 95th percentile (the newest).
const SAMPLES: usize = 4096;

/// What the hub sheds now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Nothing.
    Normal,
    /// New held calls are answered at once.
    NoHolding,
    /// And the reads that may be shed get `503 busy`.
    Busy,
}

/// The wait for the database over the last minute and the sheds, for the status row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WaitStats {
    /// The median wait of the last minute, in milliseconds.
    pub p50_ms: u64,
    /// The 95th percentile of the last minute, in milliseconds.
    pub p95_ms: u64,
    /// Held calls answered at once and requests answered `503 busy` in the last hour.
    pub shed_last_hour: u64,
}

/// The state of shedding.
#[derive(Debug, Default)]
pub struct Shedder(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    /// The smoothed wait, in microseconds.
    smoothed: f64,
    level: Option<Level>,
    /// Since when the smoothed wait stays under half the threshold.
    calm_since: Option<i64>,
    /// When a wait was last noted.
    last: i64,
    /// `(when, wait in microseconds)`, the newest last.
    samples: VecDeque<(i64, u32)>,
    /// `(minute, sheds)` of the last hour, the newest last.
    sheds: VecDeque<(i64, u64)>,
}

impl Shedder {
    /// Notes a request's `wait` for a gate at `now`, with the threshold `threshold`
    /// (zero: never shed).
    pub fn note(&self, wait: Duration, threshold: Duration, now: i64) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let micros = wait.as_micros().min(u128::from(u32::MAX)) as u32;
        state.smoothed += WEIGHT * (f64::from(micros) - state.smoothed);
        state.last = now;
        if state.samples.len() == SAMPLES {
            state.samples.pop_front();
        }
        state.samples.push_back((now, micros));
        let limit = threshold.as_micros() as f64;
        if limit == 0.0 {
            state.level = None;
            state.calm_since = None;
            return;
        }
        let wanted = if state.smoothed > 2.0 * limit {
            Level::Busy
        } else if state.smoothed > limit {
            Level::NoHolding
        } else {
            Level::Normal
        };
        let current = state.level.unwrap_or(Level::Normal);
        if wanted > current {
            if current == Level::Normal {
                tracing::warn!(
                    wait_ms = state.smoothed as u64 / 1000,
                    "requests wait for the database: shedding load"
                );
            }
            state.level = Some(wanted);
            state.calm_since = None;
            return;
        }
        // Down only after a calm spell.
        if state.smoothed < limit / 2.0 {
            let since = *state.calm_since.get_or_insert(now);
            if now - since >= CALM_SECS && current != Level::Normal {
                tracing::info!("requests no longer wait for the database: shedding stops");
                state.level = None;
                state.calm_since = None;
            }
        } else {
            state.calm_since = None;
        }
    }

    /// What is shed at `now`: nothing when no wait was noted for [`CALM_SECS`].
    pub fn level(&self, now: i64) -> Level {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match state.level {
            Some(level) if now - state.last < CALM_SECS => level,
            _ => Level::Normal,
        }
    }

    /// Counts a held call answered at once or a request answered `503 busy` at `now`.
    pub fn count(&self, now: i64) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let minute = now.div_euclid(60);
        match state.sheds.back_mut() {
            Some((at, count)) if *at == minute => *count += 1,
            _ => {
                state.sheds.push_back((minute, 1));
                while state
                    .sheds
                    .front()
                    .is_some_and(|(at, _)| *at <= minute - 60)
                {
                    state.sheds.pop_front();
                }
            }
        }
    }

    /// The minute's waits and the hour's sheds at `now`.
    pub fn stats(&self, now: i64) -> WaitStats {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut waits: Vec<u32> = (state.samples.iter())
            .filter(|(at, _)| now - at < 60)
            .map(|(_, wait)| *wait)
            .collect();
        waits.sort_unstable();
        let at = |share: usize| {
            waits
                .get((waits.len() * share / 100).min(waits.len().saturating_sub(1)))
                .map_or(0, |micros| u64::from(*micros) / 1000)
        };
        let minute = now.div_euclid(60);
        WaitStats {
            p50_ms: at(50),
            p95_ms: at(95),
            shed_last_hour: (state.sheds.iter())
                .filter(|(at, _)| *at > minute - 60)
                .map(|(_, count)| count)
                .sum(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Duration = Duration::from_millis(200);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn shedding_starts_with_long_waits_and_stops_after_a_calm_spell() {
        let shed = Shedder::default();
        for _ in 0..50 {
            shed.note(ms(1), T, 100);
        }
        assert_eq!(shed.level(100), Level::Normal);
        // One slow moment does not trip it.
        shed.note(ms(400), T, 100);
        assert_eq!(shed.level(100), Level::Normal);
        // Waits over the threshold: no more holding; over twice it: busy.
        for _ in 0..20 {
            shed.note(ms(300), T, 101);
        }
        assert_eq!(shed.level(101), Level::NoHolding);
        for _ in 0..20 {
            shed.note(ms(900), T, 102);
        }
        assert_eq!(shed.level(102), Level::Busy);
        // Falling back under the threshold changes nothing until it stays under half
        // of it for the calm spell.
        for _ in 0..30 {
            shed.note(ms(150), T, 103);
        }
        assert_eq!(shed.level(103), Level::Busy);
        for _ in 0..30 {
            shed.note(ms(1), T, 104);
        }
        shed.note(ms(1), T, 104 + CALM_SECS - 1);
        assert_eq!(shed.level(104 + CALM_SECS - 1), Level::Busy);
        // A wait over half the threshold starts the spell again.
        for _ in 0..10 {
            shed.note(ms(180), T, 104 + CALM_SECS - 1);
        }
        for _ in 0..30 {
            shed.note(ms(1), T, 120);
        }
        assert_eq!(shed.level(120), Level::Busy);
        shed.note(ms(1), T, 120 + CALM_SECS);
        assert_eq!(shed.level(120 + CALM_SECS), Level::Normal);
    }

    #[test]
    fn no_waits_for_a_while_is_calm_and_a_zero_threshold_never_sheds() {
        let shed = Shedder::default();
        for _ in 0..30 {
            shed.note(ms(900), T, 100);
        }
        assert_eq!(shed.level(100), Level::Busy);
        assert_eq!(
            shed.level(100 + CALM_SECS),
            Level::Normal,
            "nothing waited since"
        );
        let off = Shedder::default();
        for _ in 0..30 {
            off.note(ms(900), Duration::ZERO, 100);
        }
        assert_eq!(off.level(100), Level::Normal);
    }

    #[test]
    fn the_minutes_waits_and_the_hours_sheds_are_counted() {
        let shed = Shedder::default();
        assert_eq!(shed.stats(0), WaitStats::default());
        for n in 1..=100 {
            shed.note(ms(n), T, 1000);
        }
        shed.note(ms(5000), T, 900);
        let stats = shed.stats(1000);
        assert_eq!(
            (stats.p50_ms, stats.p95_ms),
            (51, 96),
            "the older one left out"
        );
        for minute in 0..70 {
            shed.count(minute * 60);
        }
        shed.count(69 * 60 + 1);
        assert_eq!(shed.stats(69 * 60 + 30).shed_last_hour, 61);
    }
}
