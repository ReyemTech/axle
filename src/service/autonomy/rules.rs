//! Autonomy's pure rules: the mode, the nudge backoff, the resume decision table, the hold
//! sentences the UI shows and where "today" starts. No store access; the service reads the
//! facts and passes them in.

use time::{Duration, OffsetDateTime, Time, UtcOffset};

use crate::settings::QuietHours;
use crate::usage::money::usd;

/// How often the autonomy pass runs.
pub const AUTONOMY_TICK: Duration = Duration::seconds(30);
/// How long after a session's task finished it may be chained the next one without waiting
/// out the idle minutes.
pub const CHAIN_WINDOW: Duration = Duration::minutes(10);
/// How long an urgent task sits before pick up offers it (instead of the idle minutes), so
/// the new-task fan-out gets the first chance. It then goes to a session idle for
/// `IDLE_SETTLE` rather than the idle minutes, as chain does.
pub const URGENT_SIT: Duration = Duration::minutes(2);
/// The longest gap between two nudges about one task: past the backoff table, a task with
/// no progress is nudged this often for as long as it is held.
pub const GAP_CAP: Duration = Duration::minutes(60);
/// The wait after nudge 1, 2 and 3 with no progress; after that, [`GAP_CAP`].
const BACKOFF_MINUTES: [i64; 3] = [5, 15, 30];

/// `work.autonomy`. Each mode includes the ones before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mode {
    Off,
    Resume,
    Pickup,
    Chain,
}

impl Mode {
    /// The mode a stored value names; anything unknown is `Off`.
    pub fn parse(s: &str) -> Mode {
        match s {
            "resume" => Mode::Resume,
            "pickup" => Mode::Pickup,
            "chain" => Mode::Chain,
            _ => Mode::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Resume => "resume",
            Mode::Pickup => "pickup",
            Mode::Chain => "chain",
        }
    }

    /// Wakes idle sessions holding an unfinished task.
    pub fn resumes(self) -> bool {
        self >= Mode::Resume
    }

    /// Routes open tasks to idle sessions holding nothing.
    pub fn picks_up(self) -> bool {
        self >= Mode::Pickup
    }

    /// Hands a session the next task as soon as its last one finished.
    pub fn chains(self) -> bool {
        self >= Mode::Chain
    }
}

/// The wait after nudge `n` (1-based) with no progress before the next one: 5, 15 and 30
/// minutes, then [`GAP_CAP`] for every nudge after. Progress restarts the count, so the
/// table starts over.
pub fn gap(n: u32) -> Duration {
    let i = n.saturating_sub(1) as usize;
    BACKOFF_MINUTES
        .get(i)
        .map_or(GAP_CAP, |m| Duration::minutes(*m))
}

/// Whether `sent` nudges without progress reach `work.autonomy_max_nudges`: the task shows
/// in Needs you as "No progress", and autonomy keeps nudging it.
pub fn flagged(sent: u32, max_nudges: u32) -> bool {
    sent >= max_nudges.max(1)
}

/// What the resume decision needs to know about one candidate task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResumeInput {
    pub now: OffsetDateTime,
    /// Since when the owner session has been idle (`turn_state_at` of an idle session).
    pub idle_since: OffsetDateTime,
    pub idle_minutes: u32,
    /// `work.autonomy_max_nudges` (K): the nudges after which the task is flagged to the
    /// human. The built-in rule keeps nudging past it.
    pub max_nudges: u32,
    /// Resume nudges sent for the task since its re-arm point.
    pub sent: u32,
    /// The newest of those.
    pub last: Option<OffsetDateTime>,
}

/// What to do about a resume candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeAction {
    /// Nothing yet.
    Wait,
    /// Send nudge `n` (1-based).
    Nudge(u32),
    /// Stop and block the task on the human. The built-in rule never returns it (owned work
    /// is never given up); a custom lifecycle policy may.
    Stop,
}

/// The spec's resume table. The owner must have been idle for the idle minutes at every
/// step (its turn after a nudge moves `idle_since`), and after nudge `n` the next one waits
/// `gap(n)` from that nudge. It never stops: past K the task is flagged ([`flagged`]) and
/// nudged every [`GAP_CAP`].
pub fn resume_decision(i: &ResumeInput) -> ResumeAction {
    let idle_long_enough = i.now - i.idle_since >= Duration::minutes(i64::from(i.idle_minutes));
    if !idle_long_enough {
        return ResumeAction::Wait;
    }
    let due = i.last.is_none_or(|last| i.now >= last + gap(i.sent));
    if i.sent == 0 || due {
        ResumeAction::Nudge(i.sent + 1)
    } else {
        ResumeAction::Wait
    }
}

/// Why autonomy is not waking anyone (or one session, or for one task) right now. Each has
/// the sentence the UI shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Hold {
    /// `work.autonomy` is `off`.
    Off,
    /// The server-wide wake pause.
    WakePaused,
    /// Inside `work.quiet_hours`; `until` is the end of the current range (local time).
    QuietHours { until: Option<Time> },
    /// The project's API-billed usage today reached `work.autonomy_daily_budget` (both in
    /// micro-dollars).
    ApiBudget { spent: f64, limit: f64 },
    /// All projects' API-billed usage today reached `work.autonomy_daily_budget_all`.
    ApiBudgetAll { spent: f64, limit: f64 },
    /// API-billed responses today that have no price, so the budget cannot be kept.
    ApiUnpriced { count: i64, model: Option<String> },
    /// The host's live busy sessions are at `work.max_parallel_builds`.
    HostBusy { host: String, busy: u32, limit: u32 },
    /// A session cap or the task gap (the wake router's detail).
    Caps(&'static str),
    /// The plan waits for the human.
    PlanSubmitted,
    /// The linked PR is at `review.max_rounds`.
    ReviewCap,
    /// The linked open PR's CI is pending.
    CiPending,
    /// An open delegation of the owner session works on the task.
    SubagentWorking,
    /// The owner session is not live.
    OwnerOffline,
    /// A subscription account is at `work.autonomy_limit_percent` of a 5-hour or weekly
    /// window: `line` is its account line, `until` the latest reset among the holding
    /// windows.
    Limit {
        label: String,
        line: String,
        until: Option<OffsetDateTime>,
    },
    /// No usable limit reading for the account (none, stale, or past its reset); `age` is
    /// how old its newest reading is.
    NoReading {
        label: String,
        age: Option<Duration>,
    },
    /// The session's billing is unknown and its account has no usable reading.
    UnknownBilling { agent: String },
    /// Several accounts of one harness were seen on the host and the session reported none.
    AmbiguousAccount {
        harness: String,
        host: String,
        count: usize,
    },
}

impl Hold {
    /// Every [`Hold::code`], in declaration order: the closed set of
    /// `axl_autonomy_held_tasks{reason}`.
    pub const CODES: [&'static str; 17] = [
        "off",
        "wake_paused",
        "quiet_hours",
        "api_budget",
        "api_budget_all",
        "api_unpriced",
        "host_busy",
        "caps",
        "plan_submitted",
        "review_cap",
        "ci_pending",
        "subagent_working",
        "owner_offline",
        "limit",
        "no_reading",
        "unknown_billing",
        "ambiguous_account",
    ];

    /// The hold's kind as a stable snake_case word (a metrics label), without its details.
    pub fn code(&self) -> &'static str {
        match self {
            Hold::Off => "off",
            Hold::WakePaused => "wake_paused",
            Hold::QuietHours { .. } => "quiet_hours",
            Hold::ApiBudget { .. } => "api_budget",
            Hold::ApiBudgetAll { .. } => "api_budget_all",
            Hold::ApiUnpriced { .. } => "api_unpriced",
            Hold::HostBusy { .. } => "host_busy",
            Hold::Caps(_) => "caps",
            Hold::PlanSubmitted => "plan_submitted",
            Hold::ReviewCap => "review_cap",
            Hold::CiPending => "ci_pending",
            Hold::SubagentWorking => "subagent_working",
            Hold::OwnerOffline => "owner_offline",
            Hold::Limit { .. } => "limit",
            Hold::NoReading { .. } => "no_reading",
            Hold::UnknownBilling { .. } => "unknown_billing",
            Hold::AmbiguousAccount { .. } => "ambiguous_account",
        }
    }

    /// The sentence the UI shows.
    pub fn text(&self) -> String {
        match self {
            Hold::Off => "Autonomy is off".into(),
            Hold::WakePaused => "Wake-ups are paused for every project".into(),
            Hold::QuietHours { until: Some(t) } => {
                format!("Quiet hours until {:02}:{:02}", t.hour(), t.minute())
            }
            Hold::QuietHours { until: None } => "Quiet hours".into(),
            Hold::ApiBudget { spent, limit } => format!(
                "API budget reached: {} of {} (API-key sessions)",
                usd(*spent),
                usd(*limit)
            ),
            Hold::ApiBudgetAll { spent, limit } => format!(
                "API budget for all projects reached: {} of {} (API-key sessions)",
                usd(*spent),
                usd(*limit)
            ),
            Hold::ApiUnpriced { count, model } => {
                let what = if *count == 1 {
                    "1 API response today has".to_string()
                } else {
                    format!("{count} API responses today have")
                };
                let model = model
                    .as_deref()
                    .map(|m| format!(" (model `{m}`)"))
                    .unwrap_or_default();
                format!("{what} no price{model}; autonomy cannot keep the budget")
            }
            Hold::HostBusy { host, busy, limit } => format!(
                "{busy} session{} busy on `{host}` (limit {limit})",
                if *busy == 1 { "" } else { "s" }
            ),
            Hold::Caps(detail) => format!("Wake caps: {detail}"),
            Hold::PlanSubmitted => "Plan waiting for you".into(),
            Hold::ReviewCap => "Review cap reached".into(),
            Hold::CiPending => "Waiting on CI".into(),
            Hold::SubagentWorking => "A subagent is working on it".into(),
            Hold::OwnerOffline => "The session holding it is offline".into(),
            Hold::Limit { line, .. } => line.clone(),
            Hold::NoReading {
                label,
                age: Some(age),
            } => {
                let minutes = age.whole_minutes().max(0);
                format!(
                    "{label}: no limit reading for {minutes} minute{} — holding",
                    if minutes == 1 { "" } else { "s" }
                )
            }
            Hold::NoReading { label, age: None } => {
                format!("{label}: no limit reading yet — holding")
            }
            Hold::UnknownBilling { agent } => format!(
                "`{agent}`: billing unknown and no limit reading, so autonomy cannot bound it"
            ),
            Hold::AmbiguousAccount {
                harness,
                host,
                count,
            } => format!(
                "{count} {harness} accounts seen on `{host}`; Axle cannot tell which this \
                 session uses"
            ),
        }
    }
}

/// What holds resume for a task because of its pull request: the review cap
/// (`review.max_rounds` rounds requested on an open PR; `max_rounds <= 0` disables it), or CI
/// still pending on it.
pub fn task_hold(pr: Option<&crate::domain::TaskPr>, max_rounds: i64) -> Option<Hold> {
    use crate::domain::{CiState, PrState};
    let pr = pr.filter(|p| p.state == PrState::Open)?;
    if max_rounds > 0 && pr.review_rounds >= max_rounds {
        return Some(Hold::ReviewCap);
    }
    (pr.ci_state == CiState::Pending).then_some(Hold::CiPending)
}

/// The end of the quiet range `local` falls in, as a time of day; `None` outside quiet
/// hours. When ranges chain (one ends where the next starts), the end of the last.
pub fn quiet_until(hours: &QuietHours, local: Time) -> Option<Time> {
    let mut minute = u16::from(local.hour()) * 60 + u16::from(local.minute());
    let mut end = None;
    // At most one step per range, so chained ranges cannot loop.
    for _ in 0..hours.ranges.len() {
        let Some(r) = hours.ranges.iter().find(|r| r.contains(minute)) else {
            break;
        };
        end = Some(r.end);
        minute = r.end;
    }
    end.and_then(|m| Time::from_hms((m / 60) as u8, (m % 60) as u8, 0).ok())
}

/// The UTC instant of today's local midnight, for `local_now` (`Clock::local_now`).
/// `offset_at` is the server's local offset at an instant (`Clock::local_offset`), so a
/// day on which daylight saving changes starts at its real midnight, not at `local_now`'s
/// offset applied to midnight.
pub fn local_midnight(
    local_now: OffsetDateTime,
    offset_at: impl Fn(OffsetDateTime) -> UtcOffset,
) -> OffsetDateTime {
    let midnight = local_now.date().midnight();
    let guess = midnight.assume_offset(local_now.offset());
    let at_midnight = offset_at(guess);
    midnight
        .assume_offset(at_midnight)
        .to_offset(UtcOffset::UTC)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::{datetime, offset, time};

    #[test]
    fn every_hold_has_a_distinct_code() {
        let all = [
            Hold::Off,
            Hold::WakePaused,
            Hold::QuietHours { until: None },
            Hold::ApiBudget {
                spent: 1.0,
                limit: 1.0,
            },
            Hold::ApiBudgetAll {
                spent: 1.0,
                limit: 1.0,
            },
            Hold::ApiUnpriced {
                count: 1,
                model: None,
            },
            Hold::HostBusy {
                host: "mac".into(),
                busy: 1,
                limit: 1,
            },
            Hold::Caps("gap"),
            Hold::PlanSubmitted,
            Hold::ReviewCap,
            Hold::CiPending,
            Hold::SubagentWorking,
            Hold::OwnerOffline,
            Hold::Limit {
                label: "Claude".into(),
                line: "line".into(),
                until: None,
            },
            Hold::NoReading {
                label: "Claude".into(),
                age: None,
            },
            Hold::UnknownBilling { agent: "a".into() },
            Hold::AmbiguousAccount {
                harness: "codex".into(),
                host: "mac".into(),
                count: 2,
            },
        ];
        let codes: Vec<&str> = all.iter().map(Hold::code).collect();
        assert_eq!(codes, Hold::CODES, "CODES lists every code, in order");
        let unique: std::collections::HashSet<&str> = codes.iter().copied().collect();
        assert_eq!(unique.len(), codes.len(), "codes are distinct: {codes:?}");
        for c in codes {
            assert!(
                !c.is_empty() && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "snake_case: {c}"
            );
        }
    }

    #[test]
    fn mode_order() {
        assert_eq!(Mode::parse("off"), Mode::Off);
        assert_eq!(Mode::parse("on"), Mode::Off);
        assert_eq!(Mode::parse(""), Mode::Off);
        let off = Mode::Off;
        assert!(!off.resumes() && !off.picks_up() && !off.chains());
        let resume = Mode::parse("resume");
        assert!(resume.resumes() && !resume.picks_up() && !resume.chains());
        let pickup = Mode::parse("pickup");
        assert!(pickup.resumes() && pickup.picks_up() && !pickup.chains());
        let chain = Mode::parse("chain");
        assert!(chain.resumes() && chain.picks_up() && chain.chains());
        for m in [Mode::Off, Mode::Resume, Mode::Pickup, Mode::Chain] {
            assert_eq!(Mode::parse(m.as_str()), m);
        }
        assert!(
            crate::settings::AUTONOMY_MODES
                .iter()
                .all(|s| Mode::parse(s).as_str() == *s)
        );
    }

    #[test]
    fn backoff_schedule() {
        let minutes: Vec<i64> = (1..=7).map(|n| gap(n).whole_minutes()).collect();
        assert_eq!(minutes, vec![5, 15, 30, 60, 60, 60, 60]);
        assert_eq!(gap(0), Duration::minutes(5));
        assert_eq!(gap(u32::MAX), GAP_CAP);
    }

    fn input(sent: u32, last: Option<i64>, idle_for: i64, now_min: i64) -> ResumeInput {
        let t0 = datetime!(2026-12-01 9:00 UTC);
        let now = t0 + Duration::minutes(now_min);
        ResumeInput {
            now,
            idle_since: now - Duration::minutes(idle_for),
            idle_minutes: 15,
            max_nudges: 3,
            sent,
            last: last.map(|m| t0 + Duration::minutes(m)),
        }
    }

    #[test]
    fn resume_table() {
        // Never nudged: idle at least N → nudge 1; less → wait.
        assert_eq!(
            resume_decision(&input(0, None, 15, 0)),
            ResumeAction::Nudge(1)
        );
        assert_eq!(resume_decision(&input(0, None, 14, 0)), ResumeAction::Wait);
        // Nudge 1 at minute 0: the next waits 5 minutes.
        assert_eq!(
            resume_decision(&input(1, Some(0), 15, 4)),
            ResumeAction::Wait
        );
        assert_eq!(
            resume_decision(&input(1, Some(0), 15, 5)),
            ResumeAction::Nudge(2)
        );
        // Due, but the agent worked after the nudge: idle again for N first.
        assert_eq!(
            resume_decision(&input(1, Some(0), 10, 15)),
            ResumeAction::Wait
        );
        // Nudge 2 at 5: 15 minutes; nudge 3 at 20: 30 minutes.
        assert_eq!(
            resume_decision(&input(2, Some(5), 30, 19)),
            ResumeAction::Wait
        );
        assert_eq!(
            resume_decision(&input(2, Some(5), 30, 20)),
            ResumeAction::Nudge(3)
        );
        assert_eq!(
            resume_decision(&input(3, Some(20), 30, 49)),
            ResumeAction::Wait
        );
    }

    #[test]
    fn no_give_up_after_k() {
        // K = 3 nudges went unanswered: the fourth goes after 30 minutes, then hourly.
        assert_eq!(
            resume_decision(&input(3, Some(20), 30, 50)),
            ResumeAction::Nudge(4)
        );
        assert!(flagged(3, 3) && !flagged(2, 3));
        assert_eq!(
            resume_decision(&input(4, Some(50), 60, 109)),
            ResumeAction::Wait
        );
        assert_eq!(
            resume_decision(&input(4, Some(50), 60, 110)),
            ResumeAction::Nudge(5)
        );
        // Far past K (or the setting lowered since): still nudged, every hour.
        assert_eq!(
            resume_decision(&input(40, Some(0), 60, 60)),
            ResumeAction::Nudge(41)
        );
        assert_eq!(
            resume_decision(&input(40, Some(0), 60, 59)),
            ResumeAction::Wait
        );
    }

    #[test]
    fn progress_restarts_the_backoff() {
        // Progress re-arms the count (the caller counts nudges since it): the next nudge is
        // nudge 1 after the idle minutes, then 5 minutes again, not an hour.
        assert_eq!(
            resume_decision(&input(0, None, 15, 300)),
            ResumeAction::Nudge(1)
        );
        assert_eq!(
            resume_decision(&input(1, Some(300), 15, 305)),
            ResumeAction::Nudge(2)
        );
    }

    #[test]
    fn hold_sentences() {
        let cases: Vec<(Hold, &str)> = vec![
            (Hold::Off, "Autonomy is off"),
            (Hold::WakePaused, "Wake-ups are paused for every project"),
            (
                Hold::QuietHours {
                    until: Some(time!(7:00)),
                },
                "Quiet hours until 07:00",
            ),
            (Hold::QuietHours { until: None }, "Quiet hours"),
            (
                Hold::ApiBudget {
                    spent: 20_040_000.0,
                    limit: 20_000_000.0,
                },
                "API budget reached: $20.04 of $20.00 (API-key sessions)",
            ),
            (
                Hold::ApiBudgetAll {
                    spent: 100_500_000.0,
                    limit: 100_000_000.0,
                },
                "API budget for all projects reached: $100.50 of $100.00 (API-key sessions)",
            ),
            (
                Hold::ApiUnpriced {
                    count: 3,
                    model: Some("x".into()),
                },
                "3 API responses today have no price (model `x`); autonomy cannot keep the budget",
            ),
            (
                Hold::ApiUnpriced {
                    count: 1,
                    model: None,
                },
                "1 API response today has no price; autonomy cannot keep the budget",
            ),
            (
                Hold::HostBusy {
                    host: "mbp".into(),
                    busy: 3,
                    limit: 3,
                },
                "3 sessions busy on `mbp` (limit 3)",
            ),
            (
                Hold::Caps("session cap: 1 wake per minute"),
                "Wake caps: session cap: 1 wake per minute",
            ),
            (Hold::PlanSubmitted, "Plan waiting for you"),
            (Hold::ReviewCap, "Review cap reached"),
            (Hold::CiPending, "Waiting on CI"),
            (Hold::SubagentWorking, "A subagent is working on it"),
            (Hold::OwnerOffline, "The session holding it is offline"),
            (
                Hold::Limit {
                    label: "Claude (mbp)".into(),
                    line: "Claude (mbp) week: 81% (resets Tue 09:00) — holding".into(),
                    until: None,
                },
                "Claude (mbp) week: 81% (resets Tue 09:00) — holding",
            ),
            (
                Hold::NoReading {
                    label: "Claude (mbp)".into(),
                    age: Some(Duration::minutes(40)),
                },
                "Claude (mbp): no limit reading for 40 minutes — holding",
            ),
            (
                Hold::NoReading {
                    label: "Claude (mbp)".into(),
                    age: None,
                },
                "Claude (mbp): no limit reading yet — holding",
            ),
            (
                Hold::UnknownBilling {
                    agent: "p/mbp/opencode".into(),
                },
                "`p/mbp/opencode`: billing unknown and no limit reading, so autonomy cannot \
                 bound it",
            ),
            (
                Hold::AmbiguousAccount {
                    harness: "Claude".into(),
                    host: "mbp".into(),
                    count: 2,
                },
                "2 Claude accounts seen on `mbp`; Axle cannot tell which this session uses",
            ),
        ];
        for (hold, text) in cases {
            assert_eq!(hold.text(), text, "{hold:?}");
        }
    }

    #[test]
    fn task_hold_reads_the_open_pr() {
        use crate::domain::{CiState, PrState, ReviewState, TaskPr};
        let pr = |state, ci, rounds| TaskPr {
            task_id: crate::domain::TaskId::new(),
            project_id: crate::domain::ProjectId::new(),
            repo: "acme/web".into(),
            number: Some(7),
            url: "https://github.com/acme/web/pull/7".into(),
            linked_by: crate::domain::PrLinkedBy::Agent,
            head_ref: None,
            base_ref: None,
            head_sha: None,
            title: None,
            state,
            merged_at: None,
            merge_commit_sha: None,
            ci_state: ci,
            ci_failing: vec![],
            checked_at: None,
            mergeable: None,
            review_state: ReviewState::None,
            review_comment_cursor: 0,
            review_cursor: 0,
            review_rounds: rounds,
            review_marks: Default::default(),
            linked_at: time::OffsetDateTime::UNIX_EPOCH,
            position: 1,
            of: 1,
            stacked_on: None,
            restack_sha: None,
            default_branch: None,
            ci_failing_since: None,
            closed_at: None,
            merge_queue: None,
        };
        assert_eq!(task_hold(None, 5), None);
        assert_eq!(
            task_hold(Some(&pr(PrState::Open, CiState::Passing, 4)), 5),
            None
        );
        assert_eq!(
            task_hold(Some(&pr(PrState::Open, CiState::Passing, 5)), 5),
            Some(Hold::ReviewCap)
        );
        assert_eq!(
            task_hold(Some(&pr(PrState::Open, CiState::Passing, 99)), 0),
            None
        );
        assert_eq!(
            task_hold(Some(&pr(PrState::Open, CiState::Pending, 0)), 5),
            Some(Hold::CiPending)
        );
        // A closed or merged PR holds nothing.
        assert_eq!(
            task_hold(Some(&pr(PrState::Merged, CiState::Pending, 9)), 5),
            None
        );
    }

    #[test]
    fn quiet_until_ends_the_current_range() {
        use crate::settings::QuietRange;
        let hours = QuietHours {
            ranges: vec![
                QuietRange {
                    start: 22 * 60,
                    end: 7 * 60,
                },
                QuietRange {
                    start: 12 * 60,
                    end: 13 * 60,
                },
                QuietRange {
                    start: 13 * 60,
                    end: 13 * 60 + 30,
                },
            ],
            human_mail_only: true,
        };
        assert_eq!(quiet_until(&hours, time!(23:00)), Some(time!(7:00)));
        assert_eq!(quiet_until(&hours, time!(3:15)), Some(time!(7:00)));
        assert_eq!(quiet_until(&hours, time!(12:10)), Some(time!(13:30)));
        assert_eq!(quiet_until(&hours, time!(7:00)), None);
        assert_eq!(quiet_until(&QuietHours::default(), time!(3:00)), None);
    }

    #[test]
    fn local_midnight_offsets() {
        // UTC−5 at 01:30 local (06:30 UTC): today began at 05:00 UTC.
        let local = datetime!(2026-12-01 6:30 UTC).to_offset(offset!(-5));
        assert_eq!(local.hour(), 1);
        assert_eq!(
            local_midnight(local, |_| offset!(-5)),
            datetime!(2026-12-01 5:00 UTC)
        );
        // UTC−5 at 23:30 local (04:30 UTC the next day) is still the same local day.
        let late = datetime!(2026-12-02 4:30 UTC).to_offset(offset!(-5));
        assert_eq!(
            local_midnight(late, |_| offset!(-5)),
            datetime!(2026-12-01 5:00 UTC)
        );
        // UTC itself.
        assert_eq!(
            local_midnight(datetime!(2026-12-01 13:00 UTC), |_| UtcOffset::UTC),
            datetime!(2026-12-01 0:00 UTC)
        );
        // New York, 2026-11-01: daylight saving ends at 06:00 UTC (02:00 EDT → 01:00 EST).
        // At noon EST the day began at midnight EDT, 04:00 UTC, not 05:00.
        let ny = |at: OffsetDateTime| {
            if at < datetime!(2026-11-01 6:00 UTC) {
                offset!(-4)
            } else {
                offset!(-5)
            }
        };
        let noon = datetime!(2026-11-01 17:00 UTC).to_offset(offset!(-5));
        assert_eq!(noon.hour(), 12);
        assert_eq!(local_midnight(noon, ny), datetime!(2026-11-01 4:00 UTC));
    }
}
