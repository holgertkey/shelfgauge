//! The contact window (V3 Phase 45, concept decision 7): when this library's computer
//! is usually online, computed from its own history and published in its sealed
//! catalog ([`ContactWindow`]), so a member's device can say "usually online 19–23"
//! while the library is off.
//!
//! The history is one row per UTC hour in which this computer reached its hub
//! (`hub_presence`, [`note`]). The window ([`compute`]) holds the hours of the week
//! online in at least `[hub] window_share` percent of the weeks observed (at most
//! `window_weeks`); the library is *always* online when it was so in at least
//! `window_always` percent of all hours observed. Nothing is published before
//! [`MIN_HISTORY_HOURS`] of history, nor with `[hub] show_online` off. The window
//! tells when a home is occupied: it goes only into the catalog sealed for the
//! library's own members, and it is never logged.

use rusqlite::{Connection, params};
use shelfgauge_core::catalog::{ContactWindow, HOURS_PER_WEEK, hour_of_week};

use crate::config::HubConfig;
use crate::storage::StorageError;

/// The history needed before a window is published: 7 days.
pub const MIN_HISTORY_HOURS: i64 = 7 * 24;

/// Notes that this computer reached its hub at `now` (Unix seconds) and forgets the
/// hours older than `weeks` weeks.
pub fn note(conn: &Connection, now: i64, weeks: u32) -> Result<(), StorageError> {
    let hour = now.div_euclid(3600);
    conn.execute(
        "INSERT OR IGNORE INTO hub_presence (hour) VALUES (?1)",
        [hour],
    )?;
    conn.execute(
        "DELETE FROM hub_presence WHERE hour < ?1",
        [hour - i64::from(weeks) * HOURS_PER_WEEK as i64],
    )?;
    Ok(())
}

/// The hours noted (Unix hours), ascending.
pub fn hours(conn: &Connection) -> Result<Vec<i64>, StorageError> {
    let mut stmt = conn.prepare("SELECT hour FROM hub_presence ORDER BY hour")?;
    let rows = stmt.query_map([], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The contact window to publish at `now` under `config` (`None` with `show_online`
/// off), from the history in `conn`.
pub fn window(
    conn: &Connection,
    config: &HubConfig,
    now: i64,
) -> Result<Option<ContactWindow>, StorageError> {
    if !config.show_online {
        return Ok(None);
    }
    Ok(compute(
        &hours(conn)?,
        now,
        config.window_weeks,
        config.window_share,
        config.window_always,
    ))
}

/// The contact window from the Unix hours `present` (ascending; any order works) at
/// `now`: over the completed hours of the last `weeks` weeks since the first hour
/// noted, the hours of the week online in at least `share` percent of the times they
/// were observed, and *always* when at least `always` percent of all hours were
/// online. `None` before [`MIN_HISTORY_HOURS`] of history, and when no hour qualifies.
///
/// # Examples
///
/// ```
/// use shelfgauge::hub_client::presence::compute;
///
/// // Two weeks, online every day 19:00–23:00 UTC.
/// let now = 1_796_083_200; // Tuesday 2026-12-01 00:00 UTC
/// let start = now / 3600 - 14 * 24;
/// let present: Vec<i64> = (start..now / 3600).filter(|h| (19..23).contains(&(h % 24))).collect();
/// let window = compute(&present, now, 4, 50, 95).unwrap();
/// assert!(!window.always);
/// assert_eq!(window.hour_list().len(), 7 * 4);
/// assert!(window.has(19) && window.has(22) && !window.has(23));
/// ```
pub fn compute(
    present: &[i64],
    now: i64,
    weeks: u32,
    share: u32,
    always: u32,
) -> Option<ContactWindow> {
    let current = now.div_euclid(3600);
    let oldest = current - i64::from(weeks) * HOURS_PER_WEEK as i64;
    let first = present
        .iter()
        .copied()
        .filter(|h| *h >= oldest && *h < current)
        .min()?;
    if current - first < MIN_HISTORY_HOURS {
        return None;
    }
    // Per hour of the week: how often it was observed and how often online.
    let mut observed = [0u32; HOURS_PER_WEEK];
    let mut online = [0u32; HOURS_PER_WEEK];
    for hour in first..current {
        observed[hour_of_week(hour * 3600)] += 1;
    }
    for hour in present.iter().filter(|h| (first..current).contains(*h)) {
        online[hour_of_week(hour * 3600)] += 1;
    }
    let total: u32 = observed.iter().sum();
    let total_online: u32 = online.iter().sum();
    let is_always = u64::from(total_online) * 100 >= u64::from(always) * u64::from(total);
    let hours = (0..HOURS_PER_WEEK).filter(|h| {
        online[*h] > 0 && u64::from(online[*h]) * 100 >= u64::from(share) * u64::from(observed[*h])
    });
    let window = ContactWindow::of_hours(hours, is_always);
    (window.always || !window.hour_list().is_empty()).then_some(window)
}

/// Notes the presence through `conn` at `now` (as [`note`]), logging a failure
/// instead of returning it: the history is a convenience.
pub fn note_quietly(conn: &Connection, now: i64, weeks: u32) {
    if let Err(e) = note(conn, now, weeks) {
        tracing::warn!(error = %e, "cannot note the contact window's history");
    }
}

/// Stores the Unix hours `hours` as the history (tests and tools).
#[doc(hidden)]
pub fn set_hours(conn: &Connection, hours: &[i64]) -> Result<(), StorageError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM hub_presence", [])?;
    for hour in hours {
        tx.execute(
            "INSERT OR IGNORE INTO hub_presence (hour) VALUES (?1)",
            params![hour],
        )?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Monday 2026-11-30 00:00 UTC, in Unix hours.
    const MONDAY: i64 = 1_795_996_800 / 3600;

    fn every_day(from: i64, to: i64, hours: std::ops::Range<i64>) -> Vec<i64> {
        (from..to).filter(|h| hours.contains(&(h % 24))).collect()
    }

    #[test]
    fn nothing_before_a_week_of_history() {
        // The history starts with the first hour noted: Monday 19:00.
        let present = every_day(MONDAY, MONDAY + 7 * 24, 19..23);
        let now = (MONDAY + 7 * 24 + 18) * 3600;
        assert_eq!(compute(&present, now, 4, 50, 95), None);
        let now = (MONDAY + 7 * 24 + 19) * 3600;
        assert!(compute(&present, now, 4, 50, 95).is_some());
        assert_eq!(compute(&[], now, 4, 50, 95), None);
    }

    #[test]
    fn an_hour_needs_its_share_of_the_weeks() {
        // Four weeks; Monday 08:00 online in 2 of 4 weeks, Monday 09:00 in 1 of 4.
        let start = MONDAY - 4 * 168;
        let mut present = every_day(start, MONDAY, 19..23);
        present.extend([start + 8, start + 168 + 8, start + 9]);
        let window = compute(&present, MONDAY * 3600, 4, 50, 95).unwrap();
        assert!(window.has(8), "2 of 4 weeks is half");
        assert!(!window.has(9), "1 of 4 is not");
        assert!(window.has(19) && window.has(6 * 24 + 22));
        // A higher threshold keeps only the evenings.
        let strict = compute(&present, MONDAY * 3600, 4, 75, 95).unwrap();
        assert!(!strict.has(8) && strict.has(19));
    }

    #[test]
    fn hours_older_than_the_weeks_do_not_count() {
        // Online Monday 08:00 only five weeks ago, every evening since.
        let start = MONDAY - 5 * 168;
        let mut present = every_day(start, MONDAY, 19..23);
        present.push(start + 8);
        let window = compute(&present, MONDAY * 3600, 4, 50, 95).unwrap();
        assert!(!window.has(8));
    }

    #[test]
    fn nearly_always_online_is_always() {
        let start = MONDAY - 2 * 168;
        let mut present: Vec<i64> = (start..MONDAY).collect();
        // Off for 10 hours of 336: 97 % online.
        present.retain(|h| !(start + 100..start + 110).contains(h));
        let window = compute(&present, MONDAY * 3600, 4, 50, 95).unwrap();
        assert!(window.always);
        let window = compute(&present, MONDAY * 3600, 4, 50, 98).unwrap();
        assert!(!window.always);
    }

    #[test]
    fn two_weeks_keep_a_steady_window_hour_by_hour() {
        // The shortest history the settings allow: once a week is there, the window
        // stays at every hour of the next day (it never flickers off and on).
        let start = MONDAY - 3 * 168;
        let present = every_day(start, MONDAY + 24, 19..23);
        for hour in MONDAY..MONDAY + 24 {
            let window = compute(&present, hour * 3600, 2, 50, 95);
            assert!(window.is_some_and(|w| w.has(19)), "at hour {hour}");
        }
    }

    #[test]
    fn the_history_is_kept_for_its_weeks_only() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE hub_presence (hour INTEGER PRIMARY KEY);")
            .unwrap();
        let now = MONDAY * 3600;
        note(&conn, now - 5 * 168 * 3600, 4).unwrap();
        note(&conn, now - 3600, 4).unwrap();
        note(&conn, now - 1800, 4).unwrap();
        note(&conn, now, 4).unwrap();
        assert_eq!(hours(&conn).unwrap(), vec![MONDAY - 1, MONDAY]);
    }

    #[test]
    fn no_window_with_the_online_line_off() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE hub_presence (hour INTEGER PRIMARY KEY);")
            .unwrap();
        let start = MONDAY - 2 * 168;
        set_hours(&conn, &every_day(start, MONDAY, 19..23)).unwrap();
        let mut config = HubConfig::default();
        assert!(window(&conn, &config, MONDAY * 3600).unwrap().is_some());
        config.show_online = false;
        assert_eq!(window(&conn, &config, MONDAY * 3600).unwrap(), None);
    }
}
