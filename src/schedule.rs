//! Recurring task schedules (`work.schedules`): when a schedule fires, written as a preset
//! (`daily 09:00`, `weekly mon 09:00`, `monthly 1 09:00`) or a 5-field cron expression, and
//! which slot is due now.
//!
//! Everything here is in the server's local wall-clock time, like `work.quiet_hours`. There
//! is no time-zone database, so across a daylight-saving change a run can be an hour off:
//! a slot inside the skipped spring hour fires when the clock reaches the next hour, and the
//! repeated autumn hour does not fire its slots twice (see [`due_slot`]).

use time::{Date, Duration, PrimitiveDateTime, Time};

/// How far back [`When`] looks for a matching minute: eight years, which finds every slot
/// of a schedule that fires at least once in eight years (29 February does). A rarer one
/// (`0 0 */31 3 tue`, 1 March on a Tuesday) still fires on its day; only a catch-up older
/// than this is not made.
const SEARCH_DAYS: u32 = 366 * 8;

/// With no earlier run, a slot this recent is still due, so a schedule saved a minute before
/// its slot fires, but a new schedule does not fire at once for a slot long past.
pub const FIRST_RUN_GRACE: Duration = Duration::minutes(10);

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const WEEKDAYS: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];

/// One `work.schedules` entry, read (`Effective::schedules`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    pub name: String,
    pub title: String,
    pub body: String,
    pub when: When,
    /// `if_open: stack`: a slot creates a task even while the last one is open.
    pub stack: bool,
    pub start_now: bool,
    pub priority: crate::domain::Priority,
    /// The standing job (by name) that owns the schedule's tasks, if any.
    pub job: Option<String>,
}

/// The local minutes a schedule fires at. A preset parses into the same form as cron.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct When {
    /// Bit n: minute n (0-59).
    minutes: u64,
    /// Bit n: hour n (0-23).
    hours: u64,
    /// Bit n: day of the month n (1-31).
    days: u64,
    /// Bit n: month n (1-12).
    months: u64,
    /// Bit n: weekday n, Sunday 0.
    weekdays: u64,
    /// Both day fields are restricted (neither starts with `*`): a day matching either
    /// fires, as in cron.
    either_day: bool,
}

impl When {
    /// Parses a preset (`daily HH:MM`, `weekly <day> HH:MM`, `monthly <1-28> HH:MM`) or a
    /// cron expression (`minute hour day-of-month month day-of-week`, each `*`, a number, a
    /// range `a-b`, a step `/n`, or a list of those; months and weekdays also by name).
    pub fn parse(s: &str) -> Result<When, String> {
        let words: Vec<&str> = s.split_whitespace().collect();
        let when = match words.first().map(|w| w.to_ascii_lowercase()).as_deref() {
            Some("daily") => match words[1..] {
                [at] => preset(at, None, None)?,
                _ => return Err("daily takes a time: daily 09:00".into()),
            },
            Some("weekly") => match words[1..] {
                [day, at] => {
                    let day = weekday(day).ok_or_else(|| {
                        format!("weekly {day:?}: the day must be a weekday like mon or monday")
                    })?;
                    preset(at, None, Some(day))?
                }
                _ => return Err("weekly takes a day and a time: weekly mon 09:00".into()),
            },
            Some("monthly") => match words[1..] {
                [day, at] => {
                    let day = day
                        .parse::<u32>()
                        .ok()
                        .filter(|d| (1..=28).contains(d))
                        .ok_or_else(|| format!("monthly {day:?}: the day must be from 1 to 28"))?;
                    preset(at, Some(day), None)?
                }
                _ => return Err("monthly takes a day and a time: monthly 1 09:00".into()),
            },
            _ => match words[..] {
                [m, h, dom, mon, dow] => {
                    let weekdays = field(dow, "day-of-week", 0, 7, &WEEKDAYS)?;
                    When {
                        minutes: field(m, "minute", 0, 59, &[])?,
                        hours: field(h, "hour", 0, 23, &[])?,
                        days: field(dom, "day-of-month", 1, 31, &[])?,
                        months: field(mon, "month", 1, 12, &MONTHS)?,
                        // 7 is Sunday too.
                        weekdays: (weekdays | weekdays >> 7) & 0x7f,
                        either_day: !dom.starts_with('*') && !dow.starts_with('*'),
                    }
                }
                _ => {
                    return Err(format!(
                        "{s:?} is neither a preset (daily 09:00, weekly mon 09:00, monthly 1 \
                         09:00) nor a cron expression of 5 fields (minute hour day-of-month \
                         month day-of-week)"
                    ));
                }
            },
        };
        // `0 0 31 2 *` parses but never comes. Every real date falls on every weekday in some
        // year, so it fires once some allowed month has an allowed day (29 February counts).
        // Two restricted day fields match either one, and a month has every weekday.
        let fires = when.either_day
            || (1..=12u32).any(|m| {
                bit(when.months, m)
                    && (1..=[31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][m as usize - 1])
                        .any(|d| bit(when.days, d))
            });
        if !fires {
            return Err(format!("{s:?} never fires: no date matches it"));
        }
        Ok(when)
    }

    fn day_matches(&self, d: Date) -> bool {
        let dom = bit(self.days, u32::from(d.day()));
        let dow = bit(
            self.weekdays,
            u32::from(d.weekday().number_days_from_sunday()),
        );
        bit(self.months, u32::from(u8::from(d.month())))
            && if self.either_day {
                dom || dow
            } else {
                dom && dow
            }
    }

    /// The latest matching minute at or before `at`, looking back at most [`SEARCH_DAYS`].
    fn latest_at_or_before(&self, at: PrimitiveDateTime) -> Option<PrimitiveDateTime> {
        let mut day = at.date();
        let mut last = u32::from(at.hour()) * 60 + u32::from(at.minute());
        for _ in 0..SEARCH_DAYS {
            if self.day_matches(day) {
                let found = (0..=last)
                    .rev()
                    .find(|m| bit(self.hours, m / 60) && bit(self.minutes, m % 60));
                if let Some(m) = found {
                    let t = Time::from_hms((m / 60) as u8, (m % 60) as u8, 0).ok()?;
                    return Some(PrimitiveDateTime::new(day, t));
                }
            }
            day = day.previous_day()?;
            last = 24 * 60 - 1;
        }
        None
    }

    /// The first matching minute after `at`, looking ahead at most [`SEARCH_DAYS`]: the
    /// next run the settings page previews.
    pub fn next_after(&self, at: PrimitiveDateTime) -> Option<PrimitiveDateTime> {
        let mut day = at.date();
        let mut first = u32::from(at.hour()) * 60 + u32::from(at.minute()) + 1;
        for _ in 0..SEARCH_DAYS {
            if self.day_matches(day) {
                let found =
                    (first..24 * 60).find(|m| bit(self.hours, m / 60) && bit(self.minutes, m % 60));
                if let Some(m) = found {
                    let t = Time::from_hms((m / 60) as u8, (m % 60) as u8, 0).ok()?;
                    return Some(PrimitiveDateTime::new(day, t));
                }
            }
            day = day.next_day()?;
            first = 0;
        }
        None
    }
}

/// The slot to fire now, if any: the latest slot at or before `now` and after `last_fired`
/// (both local wall-clock times, `last_fired` as this returned it). However many slots
/// passed while the server was down, it returns one, the latest. With no earlier run, only
/// a slot within [`FIRST_RUN_GRACE`] of `now` is due.
///
/// Wall-clock times make daylight saving cost at most an hour: a slot in the skipped spring
/// hour (02:30) fires once the clock reads 03:00, and in the repeated autumn hour the
/// second 01:30 is not after the first, so it does not fire again.
pub fn due_slot(
    when: &When,
    last_fired: Option<PrimitiveDateTime>,
    now: PrimitiveDateTime,
) -> Option<PrimitiveDateTime> {
    let slot = when.latest_at_or_before(now)?;
    let after = last_fired.unwrap_or(now - FIRST_RUN_GRACE);
    (slot > after).then_some(slot)
}

fn bit(mask: u64, n: u32) -> bool {
    mask & (1 << n) != 0
}

/// A preset at `HH:MM`, on day of the month `day` or on weekday `weekday` (Sunday 0), or
/// every day.
fn preset(at: &str, day: Option<u32>, weekday: Option<u32>) -> Result<When, String> {
    let minute = crate::settings::parse_clock(at)
        .ok_or_else(|| format!("{at:?}: the time must be like 09:00 (24-hour)"))?;
    Ok(When {
        minutes: 1 << (minute % 60),
        hours: 1 << (minute / 60),
        days: day.map_or(all(1, 31), |d| 1 << d),
        months: all(1, 12),
        weekdays: weekday.map_or(all(0, 6), |d| 1 << d),
        either_day: false,
    })
}

/// A weekday by name, `mon` or `monday` in any case, Sunday 0.
fn weekday(s: &str) -> Option<u32> {
    let s = s.to_ascii_lowercase();
    WEEKDAYS
        .iter()
        .position(|d| s == *d || s == d[..3])
        .map(|i| i as u32)
}

/// Bits `lo..=hi`.
fn all(lo: u32, hi: u32) -> u64 {
    (lo..=hi).fold(0, |m, n| m | 1 << n)
}

/// One cron field as a bit mask over `lo..=hi`. `names` (matched by their first three
/// letters, any case) stand for `lo`, `lo + 1`, ….
fn field(s: &str, name: &str, lo: u32, hi: u32, names: &[&str]) -> Result<u64, String> {
    let err = |why: String| format!("{name} field {s:?}: {why}");
    let value = |v: &str| -> Result<u32, String> {
        let n = match v.parse::<u32>() {
            Ok(n) => n,
            Err(_) => names
                .iter()
                .position(|n| v.eq_ignore_ascii_case(&n[..3]))
                .map(|i| lo + i as u32)
                .ok_or_else(|| err(format!("{v:?} is not a number")))?,
        };
        if (lo..=hi).contains(&n) {
            Ok(n)
        } else {
            Err(err(format!("{n} is outside {lo}-{hi}")))
        }
    };
    let mut mask = 0;
    for item in s.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((r, st)) => match st.parse::<u32>() {
                Ok(st) if st >= 1 => (r, Some(st)),
                _ => return Err(err(format!("step {st:?} must be a whole number from 1"))),
            },
            None => (item, None),
        };
        let (a, b) = match range {
            "*" => (lo, hi),
            "" => return Err(err("an item is empty".into())),
            r => match r.split_once('-') {
                Some((a, b)) => (value(a)?, value(b)?),
                // `5/15` runs from 5 to the end, as in cron.
                None => {
                    let a = value(r)?;
                    (a, if step.is_some() { hi } else { a })
                }
            },
        };
        if a > b {
            return Err(err(format!("the range {a}-{b} runs backwards")));
        }
        mask |= (a..=b)
            .step_by(step.unwrap_or(1) as usize)
            .fold(0, |m, n| m | 1 << n);
    }
    Ok(mask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    /// Every slot of `when` in `from..=to`, from repeated `due_slot` calls going backwards.
    fn slots(when: &str, from: PrimitiveDateTime, to: PrimitiveDateTime) -> Vec<String> {
        let w = When::parse(when).unwrap_or_else(|e| panic!("{when}: {e}"));
        let mut out = vec![];
        let mut at = to;
        while let Some(s) = w.latest_at_or_before(at).filter(|s| *s >= from) {
            out.push(s.to_string());
            at = s - Duration::minutes(1);
        }
        out.reverse();
        out
    }

    #[test]
    fn presets_and_cron_match_the_minutes_they_name() {
        // 2026-12-14 is a Monday.
        let (from, to) = (datetime!(2026-12-14 0:00), datetime!(2026-12-20 23:59));
        let table: &[(&str, &[&str])] = &[
            (
                "daily 09:30",
                &[
                    "2026-12-14 9:30:00.0",
                    "2026-12-15 9:30:00.0",
                    "2026-12-16 9:30:00.0",
                    "2026-12-17 9:30:00.0",
                    "2026-12-18 9:30:00.0",
                    "2026-12-19 9:30:00.0",
                    "2026-12-20 9:30:00.0",
                ],
            ),
            ("weekly wed 18:00", &["2026-12-16 18:00:00.0"]),
            ("Weekly Friday 00:00", &["2026-12-18 0:00:00.0"]),
            ("monthly 15 07:05", &["2026-12-15 7:05:00.0"]),
            (
                "30 9 * * MON-FRI",
                &[
                    "2026-12-14 9:30:00.0",
                    "2026-12-15 9:30:00.0",
                    "2026-12-16 9:30:00.0",
                    "2026-12-17 9:30:00.0",
                    "2026-12-18 9:30:00.0",
                ],
            ),
            ("0 0 * * 0", &["2026-12-20 0:00:00.0"]),
            ("0 0 * * 7", &["2026-12-20 0:00:00.0"]),
            (
                "0 12 * * 1,3,5",
                &[
                    "2026-12-14 12:00:00.0",
                    "2026-12-16 12:00:00.0",
                    "2026-12-18 12:00:00.0",
                ],
            ),
            (
                "0 8-9 15 dec *",
                &["2026-12-15 8:00:00.0", "2026-12-15 9:00:00.0"],
            ),
            ("0 0 1 * *", &[]),
            // Both day fields restricted: either matches (the 16th, or a Saturday).
            (
                "0 6 16 * sat",
                &["2026-12-16 6:00:00.0", "2026-12-19 6:00:00.0"],
            ),
            // A starred day field does not widen the other.
            ("0 6 */2 * sat", &["2026-12-19 6:00:00.0"]),
        ];
        for (when, want) in table {
            assert_eq!(slots(when, from, to), *want, "{when}");
        }
    }

    #[test]
    fn cron_steps_ranges_and_lists() {
        let (from, to) = (datetime!(2026-12-14 10:00), datetime!(2026-12-14 10:59));
        let table: &[(&str, &[&str])] = &[
            ("*/15 * * * *", &["10:00", "10:15", "10:30", "10:45"]),
            ("5/20 * * * *", &["10:05", "10:25", "10:45"]),
            ("10-20/5 * * * *", &["10:10", "10:15", "10:20"]),
            ("1,2,58-59 * * * *", &["10:01", "10:02", "10:58", "10:59"]),
            ("0 6-18/4 * * *", &["10:00"]),
            ("0 9-17/4 * * *", &[]),
            ("0 11 * * *", &[]),
        ];
        for (when, want) in table {
            let got: Vec<String> = slots(when, from, to)
                .iter()
                .map(|s| s[11..16].to_string())
                .collect();
            assert_eq!(got, *want, "{when}");
        }
        assert_eq!(
            slots("* * * * *", from, to).len(),
            60,
            "every minute of the hour"
        );
    }

    #[test]
    fn invalid_expressions_say_what_is_wrong() {
        let table = [
            ("", "is neither a preset"),
            ("daily", "daily takes a time"),
            ("daily 9:00", "the time must be like 09:00"),
            ("daily 24:00", "the time must be like 09:00"),
            ("weekly funday 09:00", "the day must be a weekday"),
            ("monthly 29 09:00", "the day must be from 1 to 28"),
            ("* * * *", "nor a cron expression of 5 fields"),
            ("60 * * * *", "minute field \"60\": 60 is outside 0-59"),
            ("* 24 * * *", "hour field \"24\": 24 is outside 0-23"),
            ("* * 0 * *", "day-of-month field \"0\": 0 is outside 1-31"),
            ("* * * 13 *", "month field \"13\": 13 is outside 1-12"),
            ("* * * * 8", "day-of-week field \"8\": 8 is outside 0-7"),
            ("*/0 * * * *", "step \"0\" must be a whole number from 1"),
            ("30-10 * * * *", "the range 30-10 runs backwards"),
            ("1,,2 * * * *", "an item is empty"),
            ("x * * * *", "\"x\" is not a number"),
            ("0 0 31 2 *", "never fires"),
        ];
        for (when, want) in table {
            let err = When::parse(when).unwrap_err();
            assert!(err.contains(want), "{when:?}: {err}");
        }
        // 29 February comes once in four years and is still accepted, and so is 1 March on a
        // Tuesday, which comes 11 years after 2022 (2033).
        assert!(When::parse("0 0 29 2 *").is_ok());
        assert!(When::parse("0 0 */31 3 tue").is_ok());
    }

    #[test]
    fn next_after_is_the_first_later_slot() {
        let at = datetime!(2026-12-14 9:00); // a Monday
        let next = |w: &str| When::parse(w).unwrap().next_after(at);
        assert_eq!(next("daily 09:00"), Some(datetime!(2026-12-15 9:00)));
        assert_eq!(next("daily 09:01"), Some(datetime!(2026-12-14 9:01)));
        assert_eq!(next("weekly fri 08:00"), Some(datetime!(2026-12-18 8:00)));
        assert_eq!(next("monthly 1 07:30"), Some(datetime!(2027-01-01 7:30)));
        assert_eq!(next("*/15 * * * *"), Some(datetime!(2026-12-14 9:15)));
        assert_eq!(next("0 0 29 2 *"), Some(datetime!(2028-02-29 0:00)));
    }

    #[test]
    fn catch_up_returns_one_slot_not_one_per_missed_slot() {
        let hourly = When::parse("0 * * * *").unwrap();
        // Down for three days: one slot is due, the latest.
        let last = datetime!(2026-12-11 9:00);
        let now = datetime!(2026-12-14 9:20);
        let slot = due_slot(&hourly, Some(last), now);
        assert_eq!(slot, Some(datetime!(2026-12-14 9:00)));
        // Once it has fired, nothing more is due until the next slot.
        assert_eq!(due_slot(&hourly, slot, now), None);
        assert_eq!(
            due_slot(&hourly, slot, datetime!(2026-12-14 10:00)),
            Some(datetime!(2026-12-14 10:00))
        );
    }

    #[test]
    fn a_first_run_fires_only_a_recent_slot() {
        let daily = When::parse("daily 09:00").unwrap();
        assert_eq!(
            due_slot(&daily, None, datetime!(2026-12-14 9:05)),
            Some(datetime!(2026-12-14 9:00))
        );
        assert_eq!(due_slot(&daily, None, datetime!(2026-12-14 15:00)), None);
        assert_eq!(due_slot(&daily, None, datetime!(2026-12-14 8:59)), None);
    }

    /// Wall-clock times (the server's local time) across daylight saving: the spring slot in
    /// the skipped hour fires late, the autumn hour's slot does not fire twice.
    #[test]
    fn daylight_saving_costs_at_most_an_hour() {
        let w = When::parse("30 2 * * *").unwrap();
        // Spring: the clock goes from 01:59 to 03:00, so 02:30 never shows; it fires at 03:00.
        assert_eq!(
            due_slot(
                &w,
                Some(datetime!(2026-03-07 2:30)),
                datetime!(2026-03-08 3:00)
            ),
            Some(datetime!(2026-03-08 2:30))
        );
        // Autumn: 01:00-01:59 comes twice; the second 01:30 is not after the first.
        let w = When::parse("30 1 * * *").unwrap();
        let first = due_slot(
            &w,
            Some(datetime!(2026-10-31 1:30)),
            datetime!(2026-11-01 1:30),
        );
        assert_eq!(first, Some(datetime!(2026-11-01 1:30)));
        assert_eq!(due_slot(&w, first, datetime!(2026-11-01 1:45)), None);
    }
}
