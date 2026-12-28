//! Normalized, privacy-safe observations that a harness stopped on a usage limit.
//!
//! Parsers in this module accept one event at a time and return only the recognized window,
//! model family, and reset instant. Callers must not persist the input payload.

pub use crate::shared::account_limits::{LimitKind, LimitStop, ModelFamily};
use time::{OffsetDateTime, PrimitiveDateTime, Time, format_description::well_known::Rfc3339};

fn model(s: &str) -> Option<ModelFamily> {
    let s = s.to_ascii_lowercase();
    if s.contains("opus") {
        Some(ModelFamily::Opus)
    } else if s.contains("sonnet") {
        Some(ModelFamily::Sonnet)
    } else if s.contains("haiku") {
        Some(ModelFamily::Haiku)
    } else {
        None
    }
}

fn kind(s: &str) -> Option<(LimitKind, Option<ModelFamily>)> {
    let s = s.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    match s.as_str() {
        "credit" | "credits" | "extra_usage" | "overage" => Some((LimitKind::Credits, None)),
        "5_hour" | "five_hour" | "session" => Some((LimitKind::FiveHour, None)),
        "weekly" | "week" | "seven_day" => Some((LimitKind::Weekly, None)),
        "opus" | "opus_weekly" | "weekly_opus" | "seven_day_opus" => {
            Some((LimitKind::ModelWeekly, Some(ModelFamily::Opus)))
        }
        "sonnet" | "sonnet_weekly" | "weekly_sonnet" | "seven_day_sonnet" => {
            Some((LimitKind::ModelWeekly, Some(ModelFamily::Sonnet)))
        }
        "haiku" | "haiku_weekly" | "weekly_haiku" | "seven_day_haiku" => {
            Some((LimitKind::ModelWeekly, Some(ModelFamily::Haiku)))
        }
        _ => None,
    }
}

fn reset(v: &serde_json::Value) -> Option<OffsetDateTime> {
    let v = v.get("resets_at").or_else(|| v.get("resetsAt"))?;
    match v {
        serde_json::Value::String(s) => OffsetDateTime::parse(s, &Rfc3339).ok(),
        serde_json::Value::Number(n) => n
            .as_i64()
            .and_then(|secs| OffsetDateTime::from_unix_timestamp(secs).ok()),
        _ => None,
    }
}

/// Parses a Claude stream-json `rate_limit_event`, `rate_limit_info`, or StopFailure's
/// `rate_limit` object. Unknown and malformed variants are ignored.
pub fn parse_claude_event(v: &serde_json::Value) -> Option<LimitStop> {
    let info = v
        .get("rate_limit_info")
        .or_else(|| v.get("rate_limit"))
        .or_else(|| v.pointer("/data/rate_limit_info"))
        .unwrap_or(v);
    let label = ["rate_limit_type", "limit_type", "type", "status"]
        .into_iter()
        .find_map(|key| info.get(key).and_then(serde_json::Value::as_str))?;
    let (kind, model) = kind(label)?;
    Some(LimitStop {
        kind,
        model,
        resets_at: reset(info),
    })
}

/// Parses a Codex `usageLimitExceeded` notification. `rateLimits` snapshots are parsed by
/// [`super::limits::snapshot_windows`] and are not themselves stop events.
pub fn parse_codex_event(v: &serde_json::Value) -> Option<LimitStop> {
    let event = v
        .get("usageLimitExceeded")
        .or_else(|| v.pointer("/params/usageLimitExceeded"))
        .or_else(|| v.pointer("/params/notification/usageLimitExceeded"))?;
    let label = match event {
        serde_json::Value::String(s) => s.as_str(),
        serde_json::Value::Object(_) => ["limitType", "limit_type", "type", "name"]
            .into_iter()
            .find_map(|key| event.get(key).and_then(serde_json::Value::as_str))?,
        _ => return None,
    };
    let (kind, model) = kind(label)?;
    Some(LimitStop {
        kind,
        model,
        resets_at: reset(event),
    })
}

/// Parses Claude Code's human limit line, for example
/// `You've hit your Opus limit · resets 3:10pm (America/Toronto)`.
///
/// The caller supplies the local-zone resolver so named zones and daylight-saving changes
/// are handled by the host's timezone database. It receives the candidate local date/time
/// and must return the corresponding UTC instant, or `None` for an ambiguous/nonexistent
/// local time. A reset at or before the current local time is interpreted as tomorrow.
pub fn parse_claude_limit_line(
    line: &str,
    local_now: PrimitiveDateTime,
    resolve_local: impl Fn(&str, PrimitiveDateTime) -> Option<OffsetDateTime>,
) -> Option<LimitStop> {
    let lower = line.to_ascii_lowercase();
    let hit = lower.find("you've hit your ")? + "you've hit your ".len();
    let rest = &line[hit..];
    let limit_at = rest.to_ascii_lowercase().find(" limit")?;
    let label = &rest[..limit_at];
    let (kind, model) = kind(label)?;
    let reset_pos = lower.find("resets ")? + "resets ".len();
    let reset_text = line[reset_pos..].trim();
    let time_text = reset_text.split_whitespace().next()?;
    let zone = reset_text.split_once('(')?.1.split_once(')')?.0.trim();
    let time = parse_clock_time(time_text)?;
    let today = local_now.date();
    let candidate = PrimitiveDateTime::new(today, time);
    let candidate = if candidate <= local_now {
        PrimitiveDateTime::new(today.next_day()?, time)
    } else {
        candidate
    };
    Some(LimitStop {
        kind,
        model,
        resets_at: resolve_local(zone, candidate),
    })
}

fn parse_clock_time(s: &str) -> Option<Time> {
    let split = s.len().checked_sub(2)?;
    let digits = s.get(..split)?;
    let meridiem = s.get(split..)?;
    let meridiem = meridiem.to_ascii_lowercase();
    if meridiem != "am" && meridiem != "pm" {
        return None;
    }
    let (hour, minute) = match digits.split_once(':') {
        Some((h, m)) => (h.parse::<u8>().ok()?, m.parse::<u8>().ok()?),
        None => (digits.parse::<u8>().ok()?, 0),
    };
    if !(1..=12).contains(&hour) || minute > 59 {
        return None;
    }
    let hour = (hour % 12) + if meridiem == "pm" { 12 } else { 0 };
    Time::from_hms(hour, minute, 0).ok()
}

/// Converts a host-local reset to UTC using the C timezone database (`TZ` and DST apply).
/// Nonexistent spring-forward times and ambiguous fall-back times return `None`.
pub fn system_local_to_utc(local: PrimitiveDateTime) -> Option<OffsetDateTime> {
    let estimate = local.assume_utc();
    let offsets = [
        crate::clock::system_local_offset(estimate),
        crate::clock::system_local_offset(estimate - time::Duration::hours(14)),
        crate::clock::system_local_offset(estimate + time::Duration::hours(14)),
    ];
    let mut matches = Vec::new();
    for offset in offsets {
        let utc = local.assume_offset(offset).to_offset(time::UtcOffset::UTC);
        if crate::clock::system_local_offset(utc) == offset && !matches.contains(&utc) {
            matches.push(utc);
        }
    }
    (matches.len() == 1).then(|| matches[0])
}

/// Resolves a reset label from Claude's CLI line. IANA names use the zone database (including
/// DST); numeric offsets are exact. Unknown abbreviations are rejected rather than guessed.
pub fn named_zone_to_utc(zone: &str, local: PrimitiveDateTime) -> Option<OffsetDateTime> {
    if let Ok(tz) = jiff::tz::TimeZone::get(zone) {
        let dt = jiff::civil::date(
            i16::try_from(local.year()).ok()?,
            i8::try_from(u8::from(local.month())).ok()?,
            i8::try_from(local.day()).ok()?,
        )
        .at(
            i8::try_from(local.hour()).ok()?,
            i8::try_from(local.minute()).ok()?,
            i8::try_from(local.second()).ok()?,
            0,
        );
        let ts = tz
            .to_ambiguous_zoned_datetime(dt)
            .unambiguous()
            .ok()?
            .timestamp();
        return OffsetDateTime::from_unix_timestamp(ts.as_second()).ok();
    }
    let offset = time::UtcOffset::parse(
        zone,
        time::format_description::parse_borrowed::<1>(
            "[offset_hour sign:mandatory]:[offset_minute]",
        )
        .ok()?,
    )
    .ok()?;
    Some(local.assume_offset(offset).to_offset(time::UtcOffset::UTC))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use time::macros::datetime;
    use time::{Date, Month};

    #[test]
    fn claude_event_extracts_model_weekly_reset_without_retaining_payload() {
        let event: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/claude/stop_failure_rate_limit.json"
        ))
        .unwrap();
        assert_eq!(
            parse_claude_event(&event),
            Some(LimitStop {
                kind: LimitKind::ModelWeekly,
                model: Some(ModelFamily::Opus),
                resets_at: Some(datetime!(2026-12-30 01:00 UTC)),
            })
        );
    }

    #[test]
    fn claude_stream_event_fixture_extracts_five_hour_reset() {
        let event: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/claude/rate_limit_event.json"
        ))
        .unwrap();
        assert_eq!(
            parse_claude_event(&event),
            Some(LimitStop {
                kind: LimitKind::FiveHour,
                model: None,
                resets_at: Some(datetime!(2026-12-29 20:10 UTC)),
            })
        );
    }

    #[test]
    fn codex_limit_event_uses_exact_window_and_rejects_ambiguous_input() {
        let event: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/codex/usage_limit_exceeded.json"
        ))
        .unwrap();
        let parsed = parse_codex_event(&event).unwrap();
        assert_eq!(parsed.kind, LimitKind::Weekly);
        assert_eq!(parsed.model, None);
        assert!(parsed.resets_at.is_some());
        assert!(parse_codex_event(&json!({"usageLimitExceeded": true})).is_none());
        assert!(parse_codex_event(&json!({"usageLimitExceeded": "unknown"})).is_none());
    }

    #[test]
    fn missing_or_invalid_reset_is_not_invented() {
        let event = json!({"rate_limit_type":"five_hour","resets_at":"tomorrow"});
        assert_eq!(
            parse_claude_event(&event),
            Some(LimitStop {
                kind: LimitKind::FiveHour,
                model: None,
                resets_at: None
            })
        );
    }

    #[test]
    fn unknown_or_malformed_limit_text_fails_open() {
        assert_eq!(kind("weekend"), None);
        assert_eq!(kind("session_error"), None);
        assert_eq!(parse_clock_time("3éx"), None);
        let local = PrimitiveDateTime::new(
            Date::from_calendar_date(2026, Month::December, 28).unwrap(),
            Time::from_hms(14, 0, 0).unwrap(),
        );
        assert_eq!(
            parse_claude_limit_line(
                "You've hit your Opus limit · resets 3éx (America/Toronto)",
                local,
                named_zone_to_utc,
            ),
            None
        );
    }

    #[test]
    fn cli_line_resolves_named_zone_for_next_local_reset() {
        let local_now = PrimitiveDateTime::new(
            Date::from_calendar_date(2026, Month::December, 28).unwrap(),
            Time::from_hms(14, 0, 0).unwrap(),
        );
        let parsed = parse_claude_limit_line(
            include_str!("../../tests/fixtures/claude/limit_line.txt").trim(),
            local_now,
            |zone, local| {
                assert_eq!(zone, "America/Toronto");
                assert_eq!(
                    local.date(),
                    Date::from_calendar_date(2026, Month::December, 29).ok()?
                );
                // Toronto is UTC−5 on this date; the resolver owns the DST decision.
                Some(
                    local
                        .assume_offset(time::UtcOffset::from_hms(-5, 0, 0).ok()?)
                        .to_offset(time::UtcOffset::UTC),
                )
            },
        )
        .unwrap();
        assert_eq!(parsed.kind, LimitKind::ModelWeekly);
        assert_eq!(parsed.model, Some(ModelFamily::Opus));
        assert_eq!(parsed.resets_at, Some(datetime!(2026-12-29 20:10 UTC)));
    }

    #[test]
    fn named_zone_resolver_uses_dst_and_rejects_ambiguous_or_unknown_zone() {
        let winter = PrimitiveDateTime::new(
            Date::from_calendar_date(2026, Month::December, 29).unwrap(),
            Time::from_hms(15, 10, 0).unwrap(),
        );
        assert_eq!(
            named_zone_to_utc("America/Toronto", winter),
            Some(datetime!(2026-12-29 20:10 UTC))
        );
        let ambiguous = PrimitiveDateTime::new(
            Date::from_calendar_date(2026, Month::November, 1).unwrap(),
            Time::from_hms(1, 30, 0).unwrap(),
        );
        assert_eq!(named_zone_to_utc("America/Toronto", ambiguous), None);
        assert_eq!(named_zone_to_utc("XYZ", winter), None);
    }
}
